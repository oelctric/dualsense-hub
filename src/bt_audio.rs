//! Sound over Bluetooth. Windows shows no audio device for a wireless DualSense,
//! so haptics (3 kHz, 8 bit) and speaker sound (Opus) travel inside HID reports,
//! one every 10.67 ms. Report layout from the SAxense and DS5Dongle projects.

use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use opus_pure::{Application, OpusDecoder, OpusEncoder, RateControl};

use crate::device::{DualSense, SoundPipe};
use crate::protocol::{self as p, bt_crc};

/// Source frames (48 kHz) that go into one report.
pub const BLOCK: usize = 512;
pub const PERIOD: Duration = Duration::from_nanos(10_666_667);
const HAPTIC_FRAMES: usize = 32;
/// The actuators take 8 bits: anything under half a step is silence to them.
const FAINTEST_SHAKE: f32 = 0.5 / 127.0;
const OPUS_FRAMES: usize = 480;
const OPUS_BYTES: usize = 200;
/// A speaker block: what it is, its size, the sound.
const SPEAKER_BYTES: usize = 2 + OPUS_BYTES;
// How much sound the controller stores before playing it. Measured delay from the
// PC to the actuators: 32 = 76 ms, 48 = 99 ms, 255 = 234 ms. At 16 it sometimes cut out.
// Heard from the speaker with two blocks to a report: 80 = 125 ms, 144 = 190 ms.
pub const LOWEST_DELAY: u8 = 32;
pub const SAFE_DELAY: u8 = 80;

/// Every audio report also says whether the microphone should keep streaming.
static MIC_LIVE: AtomicBool = AtomicBool::new(false);

/// One frame of sound: speaker left, speaker right, left actuator, right actuator.
pub type Frame = [f32; 4];

pub struct Packer {
    seq: u8,
    counter: u8,
    buffer: u8,
    encoder: OpusEncoder,
}

impl Packer {
    pub fn new(buffer: u8) -> Result<Packer, String> {
        let mut encoder =
            OpusEncoder::new(48_000, 2, Application::RestrictedLowDelay).map_err(|e| format!("Opus: {e}"))?;
        encoder.bitrate_bps = (OPUS_BYTES * 8 * 100) as i32; // 200 bytes per 10 ms
        encoder.rate_control = RateControl::Cbr;
        Ok(Packer { seq: 0, counter: 0, buffer, encoder })
    }

    /// How much sound the controller stores before playing it.
    pub fn set_buffer(&mut self, buffer: u8) {
        self.buffer = buffer;
    }

    /// The next report. `speaker` is None for vibration only, otherwise
    /// Some(true) for headphones and Some(false) for the built-in speaker.
    pub fn report(&mut self, block: &[Frame], speaker: Option<bool>) -> Result<Vec<u8>, String> {
        let at = |i: usize, c: usize| block.get(i).map_or(0.0, |f| f[c]);
        let (id, len) = if speaker.is_some() { (0x36, 398) } else { (0x32, 142) };
        let mut r = self.start(id, len, 1);
        (r[11], r[12]) = (0x92, 64); // haptics block

        // 512 frames down to 32: a plain average, the source is already only bass.
        let step = BLOCK / HAPTIC_FRAMES;
        for i in 0..HAPTIC_FRAMES {
            for side in 0..2 {
                let mean = (i * step..(i + 1) * step).map(|j| at(j, 2 + side)).sum::<f32>() / step as f32;
                r[13 + i * 2 + side] = (mean * 127.0).round().clamp(-128.0, 127.0) as i8 as u8;
            }
        }
        if let Some(headphones) = speaker {
            self.speaker(block, headphones, &mut r[77..77 + SPEAKER_BYTES])?;
        }
        Ok(sealed(r))
    }

    /// Two blocks of speaker sound in one report. The radio is short of turns, not
    /// of room: half as many reports get through where single ones break up.
    /// There is no room left for vibration.
    pub fn pair(&mut self, first: &[Frame], second: &[Frame], headphones: bool) -> Result<Vec<u8>, String> {
        let mut r = self.start(0x39, 547, 2);
        self.speaker(first, headphones, &mut r[11..11 + SPEAKER_BYTES])?;
        self.speaker(second, headphones, &mut r[11 + SPEAKER_BYTES..11 + SPEAKER_BYTES * 2])?;
        Ok(sealed(r))
    }

    /// An empty report with its number and the control block.
    fn start(&mut self, id: u8, len: usize, blocks: u8) -> Vec<u8> {
        let mut r = vec![0u8; len];
        r[0] = id;
        r[1] = self.seq << 4;
        self.seq = (self.seq + 1) & 0x0F;
        (r[2], r[3], r[4]) = (0x91, 7, 0xFE | MIC_LIVE.load(Ordering::Relaxed) as u8); // control block
        r[5..10].fill(self.buffer);
        r[10] = self.counter;
        self.counter = self.counter.wrapping_add(blocks);
        r
    }

    /// Write one block of sound for the speaker or the headphones to `out`.
    fn speaker(&mut self, block: &[Frame], headphones: bool, out: &mut [u8]) -> Result<(), String> {
        let at = |i: usize, c: usize| block.get(i).map_or(0.0, |f| f[c]);
        out[0] = 0x80 | if headphones { 0x16 } else { 0x13 };
        out[1] = OPUS_BYTES as u8; // the pad takes no other size
        // The pad plays 480 samples in 10.67 ms, so squeeze 512 into 480.
        let mut pcm = [0f32; OPUS_FRAMES * 2];
        for (j, out) in pcm.chunks_mut(2).enumerate() {
            let pos = j as f32 * BLOCK as f32 / OPUS_FRAMES as f32;
            let (i, t) = (pos as usize, pos.fract());
            for c in 0..2 {
                out[c] = at(i, c) + (at(i + 1, c) - at(i, c)) * t;
            }
        }
        self.encoder.encode(&pcm, OPUS_FRAMES, &mut out[2..]).map(|_| ()).map_err(|e| format!("Opus: {e}"))
    }
}

/// The report with its checksum filled in.
fn sealed(mut r: Vec<u8>) -> Vec<u8> {
    let end = r.len() - 4;
    let crc = bt_crc(0xA2, &r[..end]).to_le_bytes();
    r[end..].copy_from_slice(&crc);
    r
}

/// Decides what goes into each report: two blocks of plain sound together, or one
/// alone as soon as there is vibration, or when every millisecond counts.
pub struct Sender {
    packer: Packer,
    /// Sound waiting for a second block, and whether it is for the headphones.
    held: Option<(Vec<Frame>, bool)>,
}

impl Sender {
    pub fn new(buffer: u8) -> Result<Sender, String> {
        Ok(Sender { packer: Packer::new(buffer)?, held: None })
    }

    pub fn set_buffer(&mut self, buffer: u8) {
        self.packer.set_buffer(buffer);
    }

    /// Take the next block and hand `write` what is ready to go.
    pub fn push(
        &mut self,
        block: Vec<Frame>,
        speaker: Option<bool>,
        mut write: impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        // Windows adds a faint hiss to silent channels; the actuators can't play it.
        let still = block.iter().all(|f| f[2].abs().max(f[3].abs()) < FAINTEST_SHAKE);
        match speaker {
            Some(headphones) if still && self.packer.buffer > LOWEST_DELAY => match self.held.take() {
                Some((first, before)) if before == headphones => write(&self.packer.pair(&first, &block, headphones)?),
                Some((first, before)) => {
                    self.held = Some((block, headphones));
                    write(&self.packer.report(&first, Some(before))?)
                }
                None => {
                    self.held = Some((block, headphones));
                    Ok(())
                }
            },
            _ => {
                self.flush(&mut write)?;
                write(&self.packer.report(&block, speaker)?)
            }
        }
    }

    /// Send what is still waiting for a second block.
    pub fn flush(&mut self, mut write: impl FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
        match self.held.take() {
            Some((block, headphones)) => write(&self.packer.report(&block, Some(headphones))?),
            None => Ok(()),
        }
    }
}

/// The furthest a sender may fall behind and still make up for it.
pub const CATCH_UP: u32 = 8;

/// Keeps reports at the controller's pace. The radio sometimes holds one up for
/// 10 to 30 ms. The controller plays on from what it has stored meanwhile, so the
/// late ones must follow at once: skipping that time would empty its store for good.
pub struct Pace {
    due: Instant,
}

impl Pace {
    pub fn new() -> Pace {
        Pace { due: Instant::now() }
    }

    /// Start afresh: the next report is due now.
    pub fn restart(&mut self) {
        self.due = Instant::now();
    }

    /// Step on by one period. How long to wait for it, or None if so far behind
    /// that it started afresh.
    fn step(&mut self, now: Instant) -> Option<Duration> {
        self.due += PERIOD;
        if now.saturating_duration_since(self.due) > PERIOD * CATCH_UP {
            self.due = now;
            return None;
        }
        Some(self.due.saturating_duration_since(now))
    }

    /// Wait until the next report is due. False if it had to start afresh.
    pub fn wait(&mut self) -> bool {
        match self.step(Instant::now()) {
            Some(wait) => {
                if !wait.is_zero() {
                    thread::sleep(wait);
                }
                true
            }
            None => false,
        }
    }

    /// How much sound (48 kHz frames) is overdue.
    pub fn behind(&self) -> usize {
        (Instant::now().saturating_duration_since(self.due).as_secs_f64() * 48_000.0) as usize
    }
}

/// Send one report per period until `next_block` returns None. It is told how
/// many frames are overdue, so it doesn't throw those away.
pub fn stream(
    buffer: u8,
    mut next_block: impl FnMut(usize) -> Option<(Vec<Frame>, Option<bool>)>,
    mut write: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut sender = Sender::new(buffer)?;
    let mut pace = Pace::new();
    while let Some((block, speaker)) = next_block(pace.behind()) {
        sender.push(block, speaker, &mut write)?;
        pace.wait();
    }
    sender.flush(&mut write)
}

/// Play 48 kHz frames on a wireless controller and return when done.
pub fn play(samples: &[Frame], headphones: bool) -> Result<(), String> {
    play_on(None, samples, headphones)
}

pub fn play_on(path: Option<&CStr>, samples: &[Frame], headphones: bool) -> Result<(), String> {
    let mut pipe = SoundPipe::open(&mut *crate::device::hid()?, path)?;
    let speaker = samples.iter().any(|f| f[0] != 0.0 || f[1] != 0.0).then_some(headphones);
    let mut blocks = samples.chunks(BLOCK);
    stream(SAFE_DELAY, |_| blocks.next().map(|b| (b.to_vec(), speaker)), |r| pipe.send(r))
}

/// The report that turns microphone streaming on or off.
fn mic_switch(on: bool) -> Vec<u8> {
    let mut r = vec![0u8; 142];
    (r[0], r[2], r[3], r[4]) = (0x32, 0x91, 1, if on { 0x03 } else { 0x02 });
    let crc = bt_crc(0xA2, &r[..138]).to_le_bytes();
    r[138..].copy_from_slice(&crc);
    r
}

/// Start or stop the microphone stream of the controller behind `pad`.
pub fn set_mic(pad: &DualSense, on: bool) -> Result<(), String> {
    MIC_LIVE.store(on, Ordering::Relaxed);
    pad.write_report(&mic_switch(on))
}

/// The streaming microphone; dropping it switches it off again.
struct LiveMic(DualSense);

impl Drop for LiveMic {
    fn drop(&mut self) {
        MIC_LIVE.store(false, Ordering::Relaxed);
        let _ = self.0.write_report(&mic_switch(false));
    }
}

/// Record the wireless controller's microphone (48 kHz mono) while
/// `while_recording` runs. Kept in memory only.
pub fn record(seconds: f32, while_recording: impl FnOnce() + Send + 'static) -> Result<Vec<f32>, String> {
    record_on(None, seconds, while_recording)
}

pub fn record_on(
    path: Option<&CStr>,
    seconds: f32,
    while_recording: impl FnOnce() + Send + 'static,
) -> Result<Vec<f32>, String> {
    let mic = LiveMic(DualSense::open_writer(&mut *crate::device::hid()?, path)?);
    let mut decoder = OpusDecoder::new(48_000, 1).map_err(|e| format!("Opus: {e}"))?;
    MIC_LIVE.store(true, Ordering::Relaxed);
    mic.0.write_report(&mic_switch(true))?;
    let player = thread::spawn(while_recording);
    let end = Instant::now() + Duration::from_secs_f32(seconds);
    let (mut report, mut pcm, mut mono) = ([0u8; 128], vec![0f32; 5760], Vec::new());
    while Instant::now() < end {
        let n = mic.0.read_raw(&mut report, 100)?;
        let Some(frame) = p::mic_frame(&report[..n]) else { continue };
        let got = decoder.decode(frame, pcm.len(), &mut pcm).map_err(|e| format!("Opus: {e}"))?;
        mono.extend_from_slice(&pcm[..got]);
    }
    let _ = player.join();
    if mono.is_empty() {
        return Err("the controller sent no microphone sound".into());
    }
    Ok(mono)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f32, frames: usize, channel: usize) -> Vec<Frame> {
        (0..frames)
            .map(|i| {
                let mut f = [0.0; 4];
                f[channel] = 0.5 * (std::f32::consts::TAU * freq * i as f32 / 48_000.0).sin();
                f
            })
            .collect()
    }

    /// The checksum written the way the reference projects write it.
    fn reference_crc(data: &[u8]) -> u32 {
        let mut crc: u32 = !0xEADA_2D49;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
        }
        !crc
    }

    #[test]
    fn vibration_report_layout() {
        let mut packer = Packer::new(SAFE_DELAY).unwrap();
        packer.report(&[], None).unwrap();
        let r = packer.report(&vec![[0.0, 0.0, 1.0, -1.0]; BLOCK], None).unwrap();
        assert_eq!((r.len(), r[0], r[1]), (142, 0x32, 0x10));
        assert_eq!(r[2..13], [0x91, 7, 0xFE, SAFE_DELAY, SAFE_DELAY, SAFE_DELAY, SAFE_DELAY, SAFE_DELAY, 1, 0x92, 64]);
        assert!(r[13..77].chunks(2).all(|p| p == [127, 0x81]));
        assert_eq!(u32::from_le_bytes(r[138..].try_into().unwrap()), reference_crc(&r[..138]));
    }

    #[test]
    fn speaker_sound_survives_an_independent_decoder() {
        let mut packer = Packer::new(SAFE_DELAY).unwrap();
        let mut decoder = opus_decoder::OpusDecoder::new(48_000, 2).unwrap();
        let samples = tone(1000.0, BLOCK * 40, 0);
        let mut decoded = Vec::new();
        for block in samples.chunks(BLOCK) {
            let r = packer.report(block, Some(false)).unwrap();
            assert_eq!((r.len(), r[0], r[77], r[78]), (398, 0x36, 0x93, 200));
            assert_eq!(r[79], 0xF4, "CELT, full band, 10 ms, stereo");
            assert_eq!(u32::from_le_bytes(r[394..].try_into().unwrap()), reference_crc(&r[..394]));
            let mut pcm = vec![0f32; 5760 * 2];
            let n = decoder.decode_float(&r[79..279], &mut pcm, false).unwrap();
            assert_eq!(n, OPUS_FRAMES);
            decoded.extend(pcm[..n * 2].chunks(2).map(|f| f[0]));
        }
        // Skip the start-up, then expect the same loudness and pitch (x 512/480).
        let steady = &decoded[4800..];
        let rms = (steady.iter().map(|v| v * v).sum::<f32>() / steady.len() as f32).sqrt();
        assert!((0.3..0.4).contains(&rms), "rms {rms}");
        let crossings = steady.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        let pitch = crossings as f32 * 48_000.0 / steady.len() as f32;
        assert!((pitch - 1066.7).abs() < 15.0, "pitch {pitch}");
    }

    #[test]
    fn plain_sound_travels_in_pairs_and_vibration_alone() {
        let sound = |v: f32| vec![[0.1, 0.1, v, v]; BLOCK];
        let reports = |buffer: u8, blocks: Vec<Vec<Frame>>| {
            let (mut sender, mut sent) = (Sender::new(buffer).unwrap(), Vec::new());
            let mut write = |r: &[u8]| {
                let end = r.len() - 4;
                assert_eq!(u32::from_le_bytes(r[end..].try_into().unwrap()), reference_crc(&r[..end]));
                sent.push((r[0], r.len(), r[10]));
                Ok(())
            };
            for block in blocks {
                sender.push(block, Some(false), &mut write).unwrap();
            }
            sender.flush(&mut write).unwrap();
            sent
        };
        // The last number counts blocks, so the controller sees none missing.
        let mixed = vec![sound(0.0), sound(0.0001), sound(0.0), sound(0.5), sound(0.0)];
        assert_eq!(reports(SAFE_DELAY, mixed), [(0x39, 547, 0), (0x36, 398, 2), (0x36, 398, 3), (0x36, 398, 4)]);
        assert_eq!(reports(LOWEST_DELAY, vec![sound(0.0); 2]), [(0x36, 398, 0), (0x36, 398, 1)]);
    }

    #[test]
    fn a_pair_holds_two_whole_blocks() {
        let mut packer = Packer::new(SAFE_DELAY).unwrap();
        let mut decoder = opus_decoder::OpusDecoder::new(48_000, 2).unwrap();
        let samples = tone(1000.0, BLOCK * 2, 0);
        let r = packer.pair(&samples[..BLOCK], &samples[BLOCK..], true).unwrap();
        for at in [11, 213] {
            assert_eq!(r[at..at + 2], [0x96, 200]);
            let mut pcm = vec![0f32; 5760 * 2];
            assert_eq!(decoder.decode_float(&r[at + 2..at + 202], &mut pcm, false).unwrap(), OPUS_FRAMES);
        }
    }

    #[test]
    fn a_held_up_report_is_made_up_for() {
        let start = Instant::now();
        let mut pace = Pace { due: start };
        // The radio holds the first report for 35 ms: three more go at once.
        let now = start + Duration::from_millis(35);
        assert_eq!([(); 3].map(|_| pace.step(now)), [Some(Duration::ZERO); 3]);
        // Then it is back on the original beat, with nothing lost.
        assert_eq!(pace.step(now), Some(PERIOD * 4 - Duration::from_millis(35)));
        // After a long stop there is no flood of old sound.
        assert_eq!(pace.step(now + Duration::from_secs(1)), None);
    }

    #[test]
    fn reports_go_out_at_the_controllers_pace() {
        let (mut left, mut sent) = (50, 0);
        let started = Instant::now();
        stream(
            SAFE_DELAY,
            |_| {
                left -= 1;
                (left >= 0).then(|| (Vec::new(), None))
            },
            |_| {
                sent += 1;
                Ok(())
            },
        )
        .unwrap();
        let ms = started.elapsed().as_millis();
        assert_eq!(sent, 50);
        // Never faster than the pace; the upper bound is loose for a busy PC.
        assert!((500..1500).contains(&ms), "{ms} ms");
    }
}
