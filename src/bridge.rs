//! A wireless controller shown to Windows as a wired one. The free usbip-win2
//! driver plugs in a pretend USB device that this file plays: buttons and the
//! microphone come from the real controller over Bluetooth, and whatever
//! programs send (sound, vibration, triggers, lights) goes back to it. Windows
//! then offers the speaker and microphone to every program by itself.
//! Everything stays on this PC: the link is on 127.0.0.1 only.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString};
use std::io::{self, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use opus_pure::OpusDecoder;

use crate::audio;
use crate::bt_audio::{self, Frame, Pace, Sender, BLOCK, CATCH_UP, LOWEST_DELAY, SAFE_DELAY};
use crate::device::{Courier, DualSense, SoundPipe};
use crate::engine::lock;
use crate::protocol::{Audio, Output, COMMON_LEN};
use crate::system;
use crate::usb::{self, Command, Urb};

const USBIP: &str = r"C:\Program Files\USBip\usbip.exe";
/// The version this was built and tried with.
pub const DRIVER_PAGE: &str = "https://github.com/vadimgrn/usbip-win2/releases/tag/v.0.9.8.1";
/// Our own port, so another USB/IP server on the usual 3240 is not in the way.
const PORT: &str = "3241";

/// Is the usbip-win2 driver on this PC?
pub fn installed() -> bool {
    Path::new(USBIP).exists()
}

// ------------------------------------------------- what programs asked for ----

/// Parts of an output report: (flag byte, flag bit, the bytes it switches on).
const GROUPS: [(usize, u8, std::ops::Range<usize>); 9] = [
    (0, 0x04, 10..21), // right trigger
    (0, 0x08, 21..32), // left trigger
    (0, 0x10, 4..5),   // headphone volume
    (0, 0x20, 5..6),   // speaker volume
    (0, 0x40, 6..7),   // microphone volume
    (0, 0x80, 7..8),   // sound routing
    (1, 0x01, 8..9),   // mute light
    (1, 0x04, 44..47), // light bar
    (1, 0x10, 43..44), // player dots
];

/// Keep what a program set, so the app's own settings don't undo it.
fn remember(host: &mut [u8; COMMON_LEN], report: &[u8; COMMON_LEN]) {
    for (byte, bit, range) in GROUPS {
        if report[byte] & bit != 0 {
            host[byte] |= bit;
            host[range.clone()].copy_from_slice(&report[range]);
        }
    }
    // Rumble only counts while a motor runs: its flags silence the fine vibration.
    if report[0] & 0x03 != 0 {
        host[0] &= !0x03;
        host[2..4].copy_from_slice(&report[2..4]);
        if report[2] | report[3] != 0 {
            host[0] |= report[0] & 0x03;
        }
    }
}

/// What you chose in the app, which goes for what programs send as well.
#[derive(Clone, Copy)]
pub struct Wishes {
    /// How strong vibration is: 1 = as the program sent it.
    pub vibration: f32,
    /// Volumes, unless the app leaves sound alone.
    pub audio: Option<Audio>,
    /// You picked the speaker or the headphones yourself.
    pub route: bool,
}

impl Default for Wishes {
    fn default() -> Self {
        Wishes { vibration: 1.0, audio: None, route: false }
    }
}

/// Apply them to a program's report. Only the parts it sets are touched.
fn tune(report: &mut [u8; COMMON_LEN], wishes: &Wishes) {
    if report[2] | report[3] != 0 {
        for motor in &mut report[2..4] {
            *motor = (*motor as f32 * wishes.vibration).min(255.0) as u8;
        }
        if report[2] | report[3] == 0 {
            report[0] &= !0x03; // its flags would silence the fine vibration
        }
    }
    if let Some(audio) = wishes.audio {
        let mine = Output { audio: Some(audio), ..Default::default() }.common();
        report[4..7].copy_from_slice(&mine[4..7]);
        if wishes.route {
            report[7] = mine[7];
        }
    }
}

/// Lay what programs asked for over the app's own report.
fn overlay_on(host: &[u8; COMMON_LEN], app: &mut [u8; COMMON_LEN]) {
    for (byte, bit, range) in GROUPS {
        if host[byte] & bit != 0 {
            app[byte] |= bit;
            app[range.clone()].copy_from_slice(&host[range]);
        }
    }
    if host[0] & 0x03 != 0 {
        app[0] |= host[0] & 0x03;
        app[2..4].copy_from_slice(&host[2..4]);
    }
}

// ----------------------------------------------------------------- device ----

/// The connection to the driver, and the transfers still waiting for an answer.
struct Link {
    out: Mutex<TcpStream>,
    open: Mutex<HashSet<u32>>,
}

impl Link {
    fn answer(&self, urb: &Urb, status: i32, data: &[u8]) {
        if lock(&self.open).remove(&urb.seq) {
            let _ = lock(&self.out).write_all(&usb::finished(urb, status, data));
        }
    }
}

/// A sound transfer that finishes when its time has passed, like real hardware.
struct Timed {
    due: Instant,
    link: Arc<Link>,
    urb: Urb,
}

struct Gamepad {
    report: [u8; 64],
    fresh: bool,
    waiting: VecDeque<(Arc<Link>, Urb)>,
}

#[derive(Default)]
struct Mic {
    samples: VecDeque<i16>,
    primed: bool,
}

struct Device {
    /// Sends reports on to the real controller (none in tests).
    courier: Option<Courier>,
    /// Switches the microphone (none in tests).
    writer: Mutex<Option<DualSense>>,
    features: Vec<(u8, Vec<u8>)>,
    gamepad: Mutex<Gamepad>,
    host: Mutex<[u8; COMMON_LEN]>,
    wishes: Mutex<Wishes>,
    /// (which control) -> the value Windows last set.
    controls: Mutex<HashMap<(u16, u16), Vec<u8>>>,
    alternates: Mutex<[u8; 4]>,
    speaker: Mutex<VecDeque<[i16; 4]>>,
    mic: Mutex<Mic>,
    mic_wanted: AtomicBool,
    /// The controller's own sound buffer: smaller is quicker.
    buffer: AtomicU8,
    /// The PC's own sound, to be played along with what programs send here.
    mirror: Mutex<VecDeque<Frame>>,
    /// Above zero, stereo sound is also felt, this strongly (f32 bits).
    shake: AtomicU32,
    /// The defaults Windows took when this plugged in have been put back.
    settled: AtomicBool,
    headphones: AtomicBool,
    timed: (Mutex<Vec<Timed>>, Condvar),
    /// When each audio stream's queued transfers run out.
    busy_until: Mutex<HashMap<u32, Instant>>,
    stop: AtomicBool,
}

impl Device {
    fn new(courier: Option<Courier>, writer: Option<DualSense>, features: Vec<(u8, Vec<u8>)>) -> Device {
        let mut gamepad = Gamepad { report: [0; 64], fresh: false, waiting: VecDeque::new() };
        // Sticks centred, d-pad released, until the controller speaks.
        gamepad.report[..10].copy_from_slice(&[1, 128, 128, 128, 128, 0, 0, 0, 8, 0]);
        Device {
            courier,
            writer: Mutex::new(writer),
            features,
            gamepad: Mutex::new(gamepad),
            host: Mutex::new([0; COMMON_LEN]),
            wishes: Default::default(),
            controls: Default::default(),
            alternates: Default::default(),
            speaker: Default::default(),
            mic: Default::default(),
            mic_wanted: Default::default(),
            buffer: AtomicU8::new(SAFE_DELAY),
            mirror: Default::default(),
            shake: Default::default(),
            settled: Default::default(),
            headphones: Default::default(),
            timed: Default::default(),
            busy_until: Default::default(),
            stop: Default::default(),
        }
    }

    /// Speaker (unit 2) or microphone (unit 5) volume as Windows set it.
    fn gain(&self, unit: u16) -> f32 {
        let controls = lock(&self.controls);
        let get = |selector: u16| controls.get(&(unit << 8, selector << 8)).cloned().unwrap_or_default();
        if get(1).first() == Some(&1) {
            return 0.0;
        }
        match get(2)[..] {
            [low, high] => 10f32.powf(i16::from_le_bytes([low, high]) as f32 / 256.0 / 20.0),
            _ => 1.0,
        }
    }

    /// An output report from a program, to be passed to the real controller.
    fn output(&self, data: &[u8]) {
        if data.first() != Some(&0x02) || data.len() < 2 {
            return;
        }
        let mut common = [0u8; COMMON_LEN];
        let n = COMMON_LEN.min(data.len() - 1);
        common[..n].copy_from_slice(&data[1..1 + n]);
        remember(&mut lock(&self.host), &common);
        tune(&mut common, &lock(&self.wishes));
        if let Some(courier) = &self.courier {
            courier.send(common);
        }
    }

    fn set_mic(&self, on: bool) {
        if self.mic_wanted.swap(on, Ordering::Relaxed) == on {
            return;
        }
        *lock(&self.mic) = Mic::default();
        if let Some(pad) = lock(&self.writer).as_ref() {
            let _ = bt_audio::set_mic(pad, on);
        }
    }

    /// Answer a request on the control endpoint; None means "I don't do that".
    fn control(&self, urb: &Urb) -> Option<Vec<u8>> {
        let [kind, request, v0, v1, i0, i1, _, _] = urb.setup;
        let (value, index) = (u16::from_le_bytes([v0, v1]), u16::from_le_bytes([i0, i1]));
        let (class, recipient) = ((kind >> 5) & 3, kind & 0x1F);
        let ok = Some(Vec::new());
        match (class, request) {
            (0, 0x06) => match v1 {
                1 => Some(usb::DEVICE.to_vec()),
                2 => Some(usb::CONFIG.to_vec()),
                3 => usb::string(v0),
                6 => Some([&[10, 6][..], &usb::DEVICE[2..8], &[usb::DEVICE[17], 0]].concat()),
                0x21 if recipient == 1 => Some(usb::CONFIG[usb::HID_AT..usb::HID_AT + 9].to_vec()),
                0x22 if recipient == 1 && index == 3 => Some(usb::REPORT.to_vec()),
                _ => None,
            },
            (0, 0x00) => Some(vec![0, 0]),
            (0, 0x08) => Some(vec![1]),
            (0, 0x01 | 0x03 | 0x09) => ok,
            (0, 0x0A) => lock(&self.alternates).get(index as usize).map(|&a| vec![a]),
            (0, 0x0B) => {
                *lock(&self.alternates).get_mut(index as usize)? = v0;
                match index {
                    1 if v0 == 0 => lock(&self.speaker).clear(),
                    2 => self.set_mic(v0 != 0), // a program started or stopped recording
                    _ => {}
                }
                ok
            }
            // The gamepad interface.
            (1, 0x01) if recipient == 1 && index == 3 => match v1 {
                3 => self.features.iter().find(|(id, _)| *id == v0).map(|(_, data)| data.clone()),
                1 if v0 == 1 => Some(lock(&self.gamepad).report.to_vec()),
                _ => None,
            },
            (1, 0x09) if recipient == 1 && index == 3 => {
                // Feature writes (pairing, firmware) are never passed on.
                (v1 == 2).then(|| {
                    self.output(&urb.data);
                    Vec::new()
                })
            }
            (1, 0x0A | 0x0B) if recipient == 1 && index == 3 => ok,
            (1, 0x02) if recipient == 1 && index == 3 => Some(vec![0]),
            (1, 0x03) if recipient == 1 && index == 3 => Some(vec![1]),
            // Volume and mute of the sound card.
            (1, 0x01) => {
                lock(&self.controls).insert((index & 0xFF00, value & 0xFF00), urb.data.clone());
                ok
            }
            (1, 0x81..=0x84) => {
                if v1 == 1 {
                    let set = lock(&self.controls).get(&(index & 0xFF00, value & 0xFF00)).cloned();
                    return Some(set.unwrap_or_else(|| vec![0]));
                }
                let level: i16 = match request {
                    0x82 => -60 * 256, // quietest
                    0x83 => 0,         // loudest
                    0x84 => 256,       // one step
                    _ => {
                        let set = lock(&self.controls).get(&(index & 0xFF00, value & 0xFF00)).cloned();
                        return Some(set.unwrap_or_else(|| vec![0, 0]));
                    }
                };
                Some(level.to_le_bytes().to_vec())
            }
            _ => None,
        }
    }

    fn submit(&self, link: &Arc<Link>, mut urb: Urb) {
        lock(&link.open).insert(urb.seq);
        match (urb.ep, urb.input) {
            (0, _) => match self.control(&urb) {
                Some(mut reply) => {
                    reply.truncate(u16::from_le_bytes([urb.setup[6], urb.setup[7]]) as usize);
                    link.answer(&urb, 0, &reply);
                }
                None => link.answer(&urb, usb::STALL, &[]),
            },
            (4, true) => {
                let mut pad = lock(&self.gamepad);
                if pad.fresh {
                    pad.fresh = false;
                    link.answer(&urb, 0, &pad.report);
                } else {
                    pad.waiting.push_back((link.clone(), urb));
                }
            }
            (3, false) => {
                self.output(&urb.data);
                link.answer(&urb, 0, &[]);
            }
            (1, false) => {
                let mut queue = lock(&self.speaker);
                for packet in &mut urb.packets {
                    let from = (packet.offset as usize).min(urb.data.len());
                    let to = from.saturating_add(packet.length as usize).min(urb.data.len());
                    for frame in urb.data[from..to].chunks_exact(8) {
                        let sample: [i16; 4] = std::array::from_fn(|c| i16::from_le_bytes([frame[c * 2], frame[c * 2 + 1]]));
                        queue.push_back(sample);
                    }
                    packet.actual = packet.length;
                }
                // Rather drop old sound than fall behind.
                keep_newest(&mut queue, BLOCK * (CATCH_UP as usize + 2));
                drop(queue);
                self.later(link, urb);
            }
            (2, true) => self.later(link, urb),
            _ => link.answer(&urb, usb::STALL, &[]),
        }
    }

    /// Queue an audio transfer to finish one millisecond per packet from now.
    fn later(&self, link: &Arc<Link>, urb: Urb) {
        let now = Instant::now();
        let mut busy = lock(&self.busy_until);
        let start = match busy.get(&urb.ep) {
            Some(&end) if end + Duration::from_millis(50) > now => end,
            _ => now, // the stream (re)started: don't rush to catch up
        };
        let due = start + Duration::from_millis(urb.packets.len() as u64);
        busy.insert(urb.ep, due);
        drop(busy);
        lock(&self.timed.0).push(Timed { due, link: link.clone(), urb });
        self.timed.1.notify_one();
    }

    /// Fill one microphone transfer: 48 stereo frames for every millisecond.
    fn record(&self, urb: &mut Urb) -> Vec<u8> {
        let gain = self.gain(5);
        let mut mic = lock(&self.mic);
        let mut data = Vec::new();
        for packet in &mut urb.packets {
            // Wait for 20 ms in hand, so radio hiccups don't crackle.
            mic.primed = mic.samples.len() >= if mic.primed { 48 } else { 960 };
            for _ in 0..48 {
                let mono = if mic.primed { mic.samples.pop_front().unwrap_or(0) } else { 0 };
                let sample = (mono as f32 * gain) as i16;
                data.extend([sample, sample].iter().flat_map(|v| v.to_le_bytes()));
            }
            packet.actual = packet.length.min(192);
        }
        data
    }

    fn run_clock(&self) {
        while !self.stop.load(Ordering::Relaxed) {
            let mut queue = lock(&self.timed.0);
            let next = queue.iter().enumerate().min_by_key(|(_, t)| t.due).map(|(i, t)| (i, t.due));
            let Some((i, due)) = next else {
                drop(self.timed.1.wait_timeout(queue, Duration::from_millis(100)));
                continue;
            };
            let wait = due.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                drop(queue);
                thread::sleep(wait.min(Duration::from_millis(1)));
                continue;
            }
            let mut job = queue.swap_remove(i);
            drop(queue);
            let data = if job.urb.input { self.record(&mut job.urb) } else { Vec::new() };
            job.link.answer(&job.urb, 0, &data);
        }
    }

    /// Carry what programs play to the controller, only while there is something.
    fn run_speaker(&self, mut pipe: SoundPipe) {
        let Ok(mut sender) = Sender::new(SAFE_DELAY) else { return };
        let (mut playing, mut copying) = (false, false);
        // Blocks left: of silence to send, and since each kind of sound was heard.
        let (mut quiet, mut spoken, mut shaking, mut echoed) = (0u32, 0u32, 0u32, 0u32);
        let mut pace = Pace::new();
        let (mut idle_speaker, mut idle_mirror) = (Idle::new(), Idle::new());
        let mut low = audio::LowPass::new(160.0, 48_000);
        while !self.stop.load(Ordering::Relaxed) {
            let taken: Option<Vec<[i16; 4]>> = {
                let mut queue = lock(&self.speaker);
                playing = queue.len() >= if playing { BLOCK } else { BLOCK * 2 };
                playing.then(|| {
                    let block = queue.drain(..BLOCK).collect();
                    idle_speaker.trim(&mut queue);
                    block
                })
            };
            let copy: Option<Vec<Frame>> = {
                let mut queue = lock(&self.mirror);
                copying = queue.len() >= if copying { BLOCK } else { BLOCK * 2 };
                copying.then(|| {
                    let block = queue.drain(..BLOCK).collect();
                    idle_mirror.trim(&mut queue);
                    block
                })
            };
            let audible = |v: &[[i16; 4]], from: usize| v.iter().any(|f| f[from].unsigned_abs() > 3 || f[from + 1].unsigned_abs() > 3);
            let program: Option<Vec<Frame>> = match taken {
                Some(samples) if audible(&samples, 0) || audible(&samples, 2) => {
                    quiet = 90; // about a second of silence after the sound stops
                    if audible(&samples, 0) {
                        spoken = 90;
                    }
                    let volume = self.gain(2);
                    let shake = f32::from_bits(self.shake.load(Ordering::Relaxed));
                    // Leave the vibration alone when the program drives it itself.
                    let own = audible(&samples, 2);
                    let vibration = lock(&self.wishes).vibration;
                    if own {
                        shaking = 90;
                    }
                    let shaped = samples.iter().map(|f| {
                        let mut out: Frame = std::array::from_fn(|c| f[c] as f32 / 32768.0);
                        if shake > 0.0 && !own {
                            let bass = low.apply([out[0], out[1]]);
                            (out[2], out[3]) = ((bass[0] * shake).clamp(-1.0, 1.0), (bass[1] * shake).clamp(-1.0, 1.0));
                        } else {
                            (out[2], out[3]) = ((out[2] * vibration).clamp(-1.0, 1.0), (out[3] * vibration).clamp(-1.0, 1.0));
                        }
                        (out[0], out[1]) = (out[0] * volume, out[1] * volume);
                        out
                    });
                    Some(shaped.collect())
                }
                _ if quiet > 0 => {
                    quiet -= 1;
                    Some(vec![[0.0; 4]; BLOCK])
                }
                _ => None,
            };
            if copy.as_ref().is_some_and(|c| c.iter().any(|f| f[0] != 0.0 || f[1] != 0.0)) {
                echoed = 90;
            }
            let block = match (program, copy) {
                (program, Some(copy)) => mix(program, copy, spoken > 0, shaking > 0),
                (Some(program), None) => program,
                (None, None) => {
                    let _ = sender.flush(|report| pipe.send(report));
                    thread::sleep(Duration::from_millis(2));
                    pace.restart();
                    continue;
                }
            };
            let speaker = (spoken > 0 || echoed > 0).then(|| self.headphones.load(Ordering::Relaxed));
            (spoken, shaking, echoed) = (spoken.saturating_sub(1), shaking.saturating_sub(1), echoed.saturating_sub(1));
            sender.set_buffer(self.buffer.load(Ordering::Relaxed));
            let _ = sender.push(block, speaker, |report| pipe.send(report));
            if !pace.wait() {
                // Too late for what piled up: keep only the newest.
                keep_newest(&mut lock(&self.speaker), BLOCK * 2);
                keep_newest(&mut lock(&self.mirror), BLOCK * 2);
            }
        }
    }

    /// One connection from the driver, until it goes away.
    fn serve(&self, mut stream: TcpStream) -> io::Result<()> {
        stream.set_nodelay(true)?;
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        if !usb::handshake(&mut stream)? {
            return Ok(());
        }
        stream.set_read_timeout(None)?;
        let link = Arc::new(Link { out: Mutex::new(stream.try_clone()?), open: Default::default() });
        loop {
            match usb::read_command(&mut stream)? {
                Command::Submit(urb) => self.submit(&link, urb),
                Command::Unlink { seq, target } => {
                    let pending = lock(&link.open).remove(&target);
                    lock(&self.gamepad).waiting.retain(|(_, urb)| urb.seq != target);
                    lock(&link.out).write_all(&usb::unlinked(seq, pending))?;
                }
            }
        }
    }
}

// ----------------------------------------------------------------- bridge ----

/// The pretend wired controller standing in for one wireless one.
pub struct Bridge {
    /// The wireless controller it speaks for.
    pub path: CString,
    device: Arc<Device>,
    sockets: Arc<Mutex<Vec<TcpStream>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    port: Mutex<Option<String>>,
    decoder: Mutex<(Option<OpusDecoder>, Vec<f32>)>,
}

fn usbip(args: &[&str]) -> Result<String, String> {
    system::run(USBIP, &[&["-t", PORT][..], args].concat())
}

impl Bridge {
    pub fn start(path: &CStr) -> Result<Bridge, String> {
        let open = || -> Result<DualSense, String> {
            DualSense::open_writer(&mut *crate::device::hid()?, Some(path))
        };
        let writer = open()?;
        let speaker = SoundPipe::open(&mut *crate::device::hid()?, Some(path))?;
        let features = writer.features();
        let device = Arc::new(Device::new(Some(Courier::new(open()?)), Some(writer), features));
        let listener = TcpListener::bind(("127.0.0.1", PORT.parse().unwrap_or(3241)))
            .and_then(|l| l.set_nonblocking(true).map(|_| l))
            .map_err(|e| format!("port {PORT}: {e}"))?;
        let bridge = Bridge {
            path: path.to_owned(),
            device: device.clone(),
            sockets: Default::default(),
            threads: Default::default(),
            port: Default::default(),
            decoder: Mutex::new((OpusDecoder::new(48_000, 1).ok(), vec![0.0; 5760])),
        };

        let (serving, sockets) = (device.clone(), bridge.sockets.clone());
        let accept = thread::spawn(move || {
            while !serving.stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Ok(copy) = stream.try_clone() {
                            lock(&sockets).push(copy);
                        }
                        let device = serving.clone();
                        thread::spawn(move || {
                            let _ = device.serve(stream);
                        });
                    }
                    Err(_) => thread::sleep(Duration::from_millis(100)),
                }
            }
        });
        let clock = device.clone();
        let clock = thread::spawn(move || {
            audio::init_thread(true);
            clock.run_clock()
        });
        let sound = device.clone();
        let sound = thread::spawn(move || {
            audio::init_thread(true); // a busy game must not hold the sound up
            sound.run_speaker(speaker)
        });
        *lock(&bridge.threads) = vec![accept, clock, sound];

        audio::init_thread(false);
        let before = audio::defaults();

        // Forget a retry left over from a run that was cut off.
        let _ = usbip(&["attach", "--stop", "-r", "127.0.0.1", "-b", usb::BUS_ID]);
        match usbip(&["attach", "-r", "127.0.0.1", "-b", usb::BUS_ID, "--terse", "--once"]) {
            Ok(port) => {
                *lock(&bridge.port) = Some(port.trim().to_string());
                // Plugging in must not steal the PC's speaker and microphone.
                let device = bridge.device.clone();
                thread::spawn(move || {
                    audio::init_thread(false);
                    for _ in 0..40 {
                        if device.stop.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(250));
                        audio::restore_defaults(&before);
                    }
                    device.settled.store(true, Ordering::Relaxed);
                });
                Ok(bridge)
            }
            Err(e) => {
                bridge.close();
                Err(format!("USB/IP driver {e}"))
            }
        }
    }

    /// Unplug the pretend controller.
    pub fn close(&self) {
        if let Some(port) = lock(&self.port).take() {
            let _ = usbip(&["detach", "-p", &port]);
        }
        self.device.set_mic(false);
        self.device.stop.store(true, Ordering::Relaxed);
        for socket in lock(&self.sockets).drain(..) {
            let _ = socket.shutdown(Shutdown::Both);
        }
        for thread in lock(&self.threads).drain(..) {
            let _ = thread.join();
        }
    }

    /// The newest input from the real controller: the 63 bytes after the report ID.
    pub fn input(&self, payload: &[u8], headphones: bool) {
        self.device.headphones.store(headphones, Ordering::Relaxed);
        let mut pad = lock(&self.device.gamepad);
        let n = payload.len().min(63);
        pad.report[0] = 0x01;
        pad.report[1..1 + n].copy_from_slice(&payload[..n]);
        match pad.waiting.pop_front() {
            Some((link, urb)) => link.answer(&urb, 0, &pad.report),
            None => pad.fresh = true,
        }
    }

    /// One frame of the controller's microphone.
    pub fn mic(&self, frame: &[u8]) {
        if !self.device.mic_wanted.load(Ordering::Relaxed) {
            return;
        }
        let mut decoder = lock(&self.decoder);
        let (opus, pcm) = &mut *decoder;
        let (Some(opus), room) = (opus, pcm.len()) else { return };
        let Ok(n) = opus.decode(frame, room, pcm) else { return };
        let mut mic = lock(&self.device.mic);
        mic.samples.extend(pcm[..n].iter().map(|v| (v * 32767.0) as i16));
        let excess = mic.samples.len().saturating_sub(4800);
        mic.samples.drain(..excess);
    }

    /// Lay what programs set over the app's own report.
    pub fn overlay(&self, report: &mut [u8; COMMON_LEN]) {
        let mut host = *lock(&self.device.host);
        tune(&mut host, &lock(&self.device.wishes));
        overlay_on(&host, report);
    }

    pub fn set_wishes(&self, wishes: Wishes) {
        *lock(&self.device.wishes) = wishes;
    }

    /// Give the lights and triggers back to the app's settings.
    pub fn forget_programs(&self) {
        *lock(&self.device.host) = [0; COMMON_LEN];
    }

    /// Is a program playing something to the controller right now?
    pub fn set_lowest_delay(&self, on: bool) {
        self.device.buffer.store(if on { LOWEST_DELAY } else { SAFE_DELAY }, Ordering::Relaxed);
    }

    pub fn settled(&self) -> bool {
        self.device.settled.load(Ordering::Relaxed)
    }

    pub fn set_shake(&self, gain: f32) {
        self.device.shake.store(gain.to_bits(), Ordering::Relaxed);
    }

    /// One block of the PC's sound to mix in (speaker L R, haptic L R).
    pub fn mirror(&self, block: &[Frame]) {
        let mut queue = lock(&self.device.mirror);
        queue.extend(block);
        // Room for what the sender still has to make up for, and no more.
        keep_newest(&mut queue, BLOCK * (CATCH_UP as usize + 2));
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.close();
    }
}

/// Finds sound that only ever waits in a queue. What a hold-up left behind would
/// otherwise make everything after it late, for as long as the sound goes on.
struct Idle {
    least: usize,
    blocks: u32,
}

impl Idle {
    fn new() -> Idle {
        Idle { least: usize::MAX, blocks: 0 }
    }

    /// Look at the queue after each block taken; about every three seconds, drop
    /// all but one block of what was never needed in that time.
    fn trim<T>(&mut self, queue: &mut VecDeque<T>) {
        self.least = self.least.min(queue.len());
        self.blocks += 1;
        if self.blocks == 280 {
            let spare = self.least.saturating_sub(BLOCK);
            queue.drain(..spare);
            *self = Idle::new();
        }
    }
}

fn keep_newest<T>(queue: &mut VecDeque<T>, most: usize) {
    let excess = queue.len().saturating_sub(most);
    queue.drain(..excess);
}

/// A program's own sound wins; the PC's sound fills what it leaves silent. So a
/// game that only vibrates still lets the speaker play along.
fn mix(program: Option<Vec<Frame>>, copy: Vec<Frame>, speaks: bool, shakes: bool) -> Vec<Frame> {
    let Some(mut out) = program else { return copy };
    for (o, c) in out.iter_mut().zip(copy) {
        if !speaks {
            (o[0], o[1]) = (c[0], c[1]);
        }
        if !shakes {
            (o[2], o[3]) = (c[2], c[3]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn a_game_that_only_vibrates_keeps_the_speaker_playing() {
        let game = vec![[0.0, 0.0, 0.5, 0.5]];
        let pc = vec![[0.2, 0.2, 0.1, 0.1]];
        assert_eq!(mix(Some(game.clone()), pc.clone(), false, true), [[0.2, 0.2, 0.5, 0.5]]);
        assert_eq!(mix(Some(game), pc.clone(), true, true), [[0.0, 0.0, 0.5, 0.5]]);
        assert_eq!(mix(None, pc.clone(), false, false), pc);
    }

    #[test]
    fn sound_that_only_waits_is_dropped() {
        let (mut idle, mut queue) = (Idle::new(), VecDeque::from(vec![0u8; BLOCK * 6]));
        for _ in 0..279 {
            idle.trim(&mut queue);
        }
        assert_eq!(queue.len(), BLOCK * 6);
        idle.trim(&mut queue);
        assert_eq!(queue.len(), BLOCK);
        // A queue that sometimes runs low is left alone.
        queue.extend(vec![0u8; BLOCK * 4]);
        let mut idle = Idle { least: BLOCK / 2, blocks: 0 };
        for _ in 0..280 {
            idle.trim(&mut queue);
        }
        assert_eq!(queue.len(), BLOCK * 5);
    }

    fn submit(to: &mut TcpStream, seq: u32, ep: u32, input: bool, length: u32, setup: [u8; 8]) {
        let mut out = Vec::new();
        for word in [1, seq, 0x10001, input as u32, ep, 0, length, 0, 0xFFFF_FFFF, 0] {
            out.extend(word.to_be_bytes());
        }
        out.extend(setup);
        to.write_all(&out).unwrap();
    }

    fn reply(from: &mut TcpStream) -> (i32, Vec<u8>) {
        let mut head = [0u8; 48];
        from.read_exact(&mut head).unwrap();
        let word = |at: usize| u32::from_be_bytes(head[at..at + 4].try_into().unwrap());
        let mut data = vec![0u8; word(24) as usize];
        from.read_exact(&mut data).unwrap();
        (word(20) as i32, data)
    }

    /// Talk to the pretend device the way the driver does, with no driver and
    /// no controller.
    #[test]
    fn answers_like_a_wired_controller() {
        let device = Arc::new(Device::new(None, None, vec![(0x09, vec![9, 1, 2, 3])]));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut pc = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        pc.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let serving = device.clone();
        let server = thread::spawn(move || serving.serve(listener.accept().unwrap().0));

        let mut import = vec![0x01, 0x11, 0x80, 0x03, 0, 0, 0, 0];
        import.extend(*b"1-1");
        import.resize(8 + 32, 0);
        pc.write_all(&import).unwrap();
        let mut answer = [0u8; 8 + 312];
        pc.read_exact(&mut answer).unwrap();
        assert_eq!(answer[..8], [0x01, 0x11, 0x00, 0x03, 0, 0, 0, 0]);
        assert_eq!(answer[8 + 300..8 + 304], [0x05, 0x4c, 0x0c, 0xe6]);

        submit(&mut pc, 1, 0, true, 512, [0x80, 6, 0, 2, 0, 0, 0, 2]); // configuration
        assert_eq!(reply(&mut pc), (0, usb::CONFIG.to_vec()));
        submit(&mut pc, 2, 0, true, 64, [0xA1, 1, 0x09, 3, 3, 0, 64, 0]); // feature 0x09
        assert_eq!(reply(&mut pc), (0, vec![9, 1, 2, 3]));
        submit(&mut pc, 3, 0, true, 64, [0xA1, 1, 0x81, 3, 3, 0, 64, 0]); // unknown feature
        assert_eq!(reply(&mut pc).0, usb::STALL);

        // Input waits until the controller has something to say.
        submit(&mut pc, 4, 4, true, 64, [0; 8]);
        thread::sleep(Duration::from_millis(50));
        {
            let mut pad = lock(&device.gamepad);
            assert_eq!(pad.waiting.len(), 1);
            let (link, urb) = pad.waiting.pop_front().unwrap();
            link.answer(&urb, 0, &[1; 64]);
        }
        assert_eq!(reply(&mut pc), (0, vec![1; 64]));

        drop(pc);
        let _ = server.join().unwrap();
    }

    #[test]
    fn your_volume_and_vibration_go_for_games_too() {
        let audio = Audio { speaker: true, speaker_volume: 70, headphone_volume: 20, mic_volume: 30, mic_cleanup: false };
        let mut game = [0u8; COMMON_LEN];
        game[0] = 0x04 | 0x03 | 0x20 | 0x80; // right trigger, rumble, speaker volume, routing
        (game[2], game[3], game[5], game[7]) = (100, 200, 0x64, 0x20);
        game[10..21].fill(7);

        let mut half = game;
        tune(&mut half, &Wishes { vibration: 0.5, audio: Some(audio), route: false });
        assert_eq!((half[2], half[3], half[5], half[7]), (50, 100, 70, 0x20));
        assert_eq!((half[0], half[10]), (game[0], 7), "the triggers stay the game's");

        let mut routed = game;
        tune(&mut routed, &Wishes { vibration: 1.5, audio: Some(audio), route: true });
        assert_eq!((routed[2], routed[3], routed[7]), (150, 255, 0x30));

        let mut still = game;
        tune(&mut still, &Wishes { vibration: 0.0, audio: None, route: false });
        assert_eq!((still[0] & 0x03, still[5]), (0, 0x64));
    }

    #[test]
    fn what_a_program_set_stays_over_the_apps_settings() {
        let mut host = [0u8; COMMON_LEN];
        let mut game = [0u8; COMMON_LEN];
        game[0] = 0x04 | 0x03; // right trigger, rumble
        game[2] = 200;
        game[10..21].fill(7);
        remember(&mut host, &game);

        let mut app = [0u8; COMMON_LEN];
        app[1] = 0x04;
        app[44..47].copy_from_slice(&[1, 2, 3]);
        overlay_on(&host, &mut app);
        assert_eq!((app[0] & 0x07, app[2], app[10]), (0x07, 200, 7));
        assert_eq!(app[44..47], [1, 2, 3], "the game never set the light bar");

        game[2] = 0; // rumble stops: its flags must not linger
        remember(&mut host, &game);
        assert_eq!(host[0] & 0x03, 0);
    }
}
