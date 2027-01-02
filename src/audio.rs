//! Low-delay audio on WASAPI: the controller's sound card and sound-to-haptics.
//!
//! Controller output is 4 channels: 0-1 headphones/speaker, 2-3 haptic actuators.
//! Streams run on the "Pro Audio" thread priority. Shared mode uses the smallest
//! engine period the driver allows (IAudioClient3). Exclusive mode is polled:
//! the controller's USB driver signals its event about 5 ms late at every buffer
//! size (measured), but drains a steady 3 ms at a time.

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use windows::core::{implement, w, IUnknown, Interface, Ref, GUID, HRESULT, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VT_BLOB;

use crate::bridge::Bridge;
use crate::bt_audio;
use std::ffi::CString;

use windows::Win32::Devices::Properties::DEVPKEY_Device_ContainerId;
use windows::Win32::Foundation::PROPERTYKEY;

use crate::device::SoundPipe;

pub const RATE: u32 = 48_000;

pub type Result<T> = std::result::Result<T, String>;

fn win<T>(r: windows::core::Result<T>, what: &str) -> Result<T> {
    r.map_err(|e| format!("{what}: {} ({:#010x})", e.message(), e.code().0))
}

/// Per-thread audio setup: COM, plus real-time scheduling for stream threads.
pub fn init_thread(realtime: bool) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if realtime {
            let mut index = 0u32;
            let _ = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index);
        }
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { win(CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL), "audio system") }
}

/// Which speaker and microphone Windows uses now, for each of its three roles.
pub struct Defaults(Vec<(EDataFlow, ERole, String)>);

fn current_default(flow: EDataFlow, role: ERole) -> Option<(String, String)> {
    let device = unsafe { enumerator().ok()?.GetDefaultAudioEndpoint(flow, role).ok()? };
    Some((device_id(&device), friendly_name(&device)))
}

pub fn defaults() -> Defaults {
    let mut found = Vec::new();
    for flow in [eRender, eCapture] {
        for role in [eConsole, eMultimedia, eCommunications] {
            if let Some((id, _)) = current_default(flow, role) {
                found.push((flow, role, id));
            }
        }
    }
    Defaults(found)
}

/// Windows makes a newly plugged-in controller the default speaker and mic.
/// Put back whatever it took.
pub fn restore_defaults(before: &Defaults) {
    for (flow, role, id) in &before.0 {
        match current_default(*flow, *role) {
            Some((now, name)) if now != *id && name.contains("DualSense") => {
                if let Err(e) = set_default(id, *role) {
                    eprintln!("could not restore the default sound device: {e}");
                }
            }
            _ => {}
        }
    }
}

const ROLES: [ERole; 3] = [eConsole, eMultimedia, eCommunications];

fn is_controller(name: &str) -> bool {
    name.contains("DualSense") || name.contains("Wireless Controller")
}

pub fn default_is_controller() -> bool {
    current_default(eRender, eConsole).is_some_and(|(_, name)| is_controller(&name))
}

/// Headphones in the controller take over the PC's sound, as on a PS5.
#[derive(Default)]
pub struct Takeover {
    /// The PC's own speakers, one per role, controllers left out.
    speakers: [Option<String>; 3],
    /// The controller sound card that has the sound now.
    target: Option<String>,
}

impl Takeover {
    /// Note where sound goes while no controller has it.
    pub fn remember(&mut self) {
        if self.target.is_some() {
            return;
        }
        for (slot, role) in self.speakers.iter_mut().zip(ROLES) {
            if let Some((id, name)) = current_default(eRender, role) {
                if !is_controller(&name) {
                    *slot = Some(id);
                }
            }
        }
    }

    /// Make the controller in this container the PC's speaker.
    pub fn claim(&mut self, container: Option<&str>) -> Result<()> {
        if self.target.is_some() {
            return Ok(());
        }
        self.remember();
        let target = device_id(&controller(eRender, container)?);
        for role in ROLES {
            set_default(&target, role)?;
        }
        self.target = Some(target);
        Ok(())
    }

    /// Give the sound back. When only the headphones came out (`unplugged`),
    /// a speaker picked by hand in the meantime is left alone.
    pub fn release(&mut self, unplugged: bool) {
        let Some(target) = self.target.take() else { return };
        for (slot, role) in self.speakers.iter().zip(ROLES) {
            let Some(id) = slot else { continue };
            let by_hand = current_default(eRender, role).is_some_and(|(now, name)| now != target && !is_controller(&name));
            if unplugged && by_hand {
                continue;
            }
            if let Err(e) = set_default(id, role) {
                eprintln!("could not give the sound back: {e}");
            }
        }
    }
}

/// Windows has no public call for this; sound switchers all use this one,
/// unchanged since Windows 7 (IPolicyConfig::SetDefaultEndpoint).
fn set_default(id: &str, role: ERole) -> Result<()> {
    const CLASS: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
    const INTERFACE: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
    let id: Vec<u16> = id.encode_utf16().chain([0]).collect();
    unsafe {
        let object: IUnknown = win(CoCreateInstance(&CLASS, None, CLSCTX_ALL), "sound settings")?;
        let mut raw = std::ptr::null_mut::<c_void>();
        win(object.query(&INTERFACE, &mut raw).ok(), "sound settings")?;
        let table = *(raw as *const *const *const c_void);
        // 3 methods every COM object has, then 10 others, then SetDefaultEndpoint.
        let set: unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT = std::mem::transmute(*table.add(13));
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*table.add(2));
        let result = set(raw, PCWSTR(id.as_ptr()), role);
        release(raw);
        win(result.ok(), "sound settings")
    }
}

fn friendly_name(device: &IMMDevice) -> String {
    unsafe {
        device
            .OpenPropertyStore(STGM_READ)
            .and_then(|s| s.GetValue(&PKEY_Device_FriendlyName))
            .map(|v| v.to_string())
            .unwrap_or_default()
    }
}

fn device_id(device: &IMMDevice) -> String {
    unsafe {
        match device.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const c_void));
                s
            }
            Err(_) => String::new(),
        }
    }
}

/// Which physical controller to talk to.
pub struct Target {
    pub path: CString,
    pub container: Option<String>,
    /// The pretend wired controller, when it is the one sending to this pad.
    pub bridge: Option<Arc<Bridge>>,
}

fn container_of(device: &IMMDevice) -> String {
    let key = PROPERTYKEY { fmtid: DEVPKEY_Device_ContainerId.fmtid, pid: DEVPKEY_Device_ContainerId.pid };
    unsafe {
        device
            .OpenPropertyStore(STGM_READ)
            .and_then(|s| s.GetValue(&key))
            .map(|v| v.to_string())
            .unwrap_or_default()
    }
}

/// The controller's speaker (flow = eRender) or microphone (eCapture).
/// `container` picks one when several are plugged in.
pub fn controller(flow: EDataFlow, container: Option<&str>) -> Result<IMMDevice> {
    let plain = |id: &str| id.trim_matches(['{', '}']).to_uppercase();
    let mut matches = Vec::new();
    unsafe {
        let list = win(enumerator()?.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE), "list devices")?;
        for i in 0..win(list.GetCount(), "count devices")? {
            let device = win(list.Item(i), "open device")?;
            let name = friendly_name(&device);
            if name.contains("DualSense") || name.contains("Wireless Controller") {
                if container.is_some_and(|c| plain(c) == plain(&container_of(&device))) {
                    return Ok(device);
                }
                matches.push(device);
            }
        }
    }
    // With only one there is nothing to mix up.
    if matches.len() > 1 && container.is_some() {
        return Err("can't tell which sound card belongs to this controller".into());
    }
    matches.into_iter().next().ok_or_else(|| "controller audio not found (it needs a USB cable)".into())
}

/// The programs (process IDs) that play sound on any speaker, or did a moment ago.
pub fn programs_with_sound() -> Result<HashSet<u32>> {
    let mut found = HashSet::new();
    unsafe {
        let list = win(enumerator()?.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE), "list devices")?;
        for i in 0..win(list.GetCount(), "count devices")? {
            let sessions = list
                .Item(i)
                .and_then(|device| device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None))
                .and_then(|manager| manager.GetSessionEnumerator());
            let Ok(sessions) = sessions else { continue };
            for n in 0..sessions.GetCount().unwrap_or(0) {
                let session = sessions.GetSession(n).and_then(|s| s.cast::<IAudioSessionControl2>());
                let Ok(session) = session else { continue };
                if session.GetState().is_ok_and(|state| state != AudioSessionStateExpired) {
                    found.extend(session.GetProcessId().ok().filter(|&id| id != 0));
                }
            }
        }
    }
    Ok(found)
}

pub fn default_output() -> Result<IMMDevice> {
    unsafe { win(enumerator()?.GetDefaultAudioEndpoint(eRender, eConsole), "default speakers") }
}

pub fn default_output_id() -> String {
    default_output().map(|d| device_id(&d)).unwrap_or_default()
}

struct Event(HANDLE);
impl Event {
    fn new() -> Result<Self> {
        unsafe { Ok(Event(win(CreateEventW(None, false, false, PCWSTR::null()), "event")?)) }
    }
    fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Sample {
    F32,
    I16,
}

struct MixFormat(*mut WAVEFORMATEX);
impl MixFormat {
    fn of(client: &IAudioClient) -> Result<Self> {
        unsafe { Ok(MixFormat(win(client.GetMixFormat(), "mix format")?)) }
    }
    fn channels(&self) -> usize {
        unsafe { (*self.0).nChannels as usize }
    }
    fn rate(&self) -> u32 {
        unsafe { (*self.0).nSamplesPerSec }
    }
    /// Shared-mode mix formats are 32-bit float; anything else is refused.
    fn check_float(&self) -> Result<()> {
        unsafe {
            let tag = (*self.0).wFormatTag as u32;
            let float = tag == WAVE_FORMAT_IEEE_FLOAT
                || (tag == WAVE_FORMAT_EXTENSIBLE && {
                    let sub = std::ptr::addr_of!((*(self.0 as *const WAVEFORMATEXTENSIBLE)).SubFormat).read_unaligned();
                    sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
                });
            if float && (*self.0).wBitsPerSample == 32 {
                Ok(())
            } else {
                Err("unexpected audio format".into())
            }
        }
    }
}
impl Drop for MixFormat {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 as *const c_void)) }
    }
}

/// 16-bit, 4-channel, 48 kHz: what the controller takes in exclusive mode.
fn exclusive_format() -> WAVEFORMATEXTENSIBLE {
    let mut f = WAVEFORMATEXTENSIBLE::default();
    f.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE as u16;
    f.Format.nChannels = 4;
    f.Format.nSamplesPerSec = RATE;
    f.Format.wBitsPerSample = 16;
    f.Format.nBlockAlign = 8;
    f.Format.nAvgBytesPerSec = RATE * 8;
    f.Format.cbSize = 22;
    f.Samples.wValidBitsPerSample = 16;
    f.dwChannelMask = 0x33; // front left/right, back left/right
    f.SubFormat = windows::core::GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71); // PCM
    f
}

/// What a recording of one program comes in: 48 kHz floats, front and back pairs.
fn program_format() -> WAVEFORMATEXTENSIBLE {
    let mut f = exclusive_format();
    f.Format.wBitsPerSample = 32;
    f.Format.nBlockAlign = 16;
    f.Format.nAvgBytesPerSec = RATE * 16;
    f.Samples.wValidBitsPerSample = 32;
    f.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    f
}

/// Says when Windows has finished opening a recording of one program.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Opened(Arc<Event>);
impl IActivateAudioInterfaceCompletionHandler_Impl for Opened_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        unsafe { SetEvent(self.0 .0) }
    }
}

/// Skip Windows' effects processing (it adds delay). Not every device allows it.
fn set_raw(client: &IAudioClient3) {
    let props = AudioClientProperties {
        cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
        bIsOffload: false.into(),
        eCategory: AudioCategory_Media,
        Options: AUDCLNT_STREAMOPTIONS_RAW,
    };
    unsafe {
        let _ = client.SetClientProperties(&props);
    }
}

struct Render {
    client: IAudioClient3,
    service: IAudioRenderClient,
    event: Event,
    channels: usize,
    rate: u32,
    sample: Sample,
    exclusive: bool,
    /// Frames the engine consumes per wake-up.
    period_frames: u32,
    /// Frames kept queued for the device: the delay this stream adds.
    target_frames: u32,
}

impl Render {
    fn activate(device: &IMMDevice) -> Result<IAudioClient3> {
        unsafe { win(device.Activate(CLSCTX_ALL, None), "open output") }
    }

    /// Smallest-period shared stream; falls back to the normal 10 ms one.
    fn shared(device: &IMMDevice) -> Result<Render> {
        let event = Event::new()?;
        let mut client = Self::activate(device)?;
        set_raw(&client);
        let format = MixFormat::of(&client)?;
        format.check_float()?;
        let (mut default, mut fundamental, mut min, mut max) = (0, 0, 0, 0);
        let mut period = 0;
        unsafe {
            let low = client
                .GetSharedModeEnginePeriod(format.0, &mut default, &mut fundamental, &mut min, &mut max)
                .and_then(|_| client.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, min, format.0, None));
            if low.is_ok() {
                period = min;
            } else {
                client = Self::activate(device)?;
                win(
                    client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 0, 0, format.0, None),
                    "start output",
                )?;
            }
        }
        Self::finish(client, event, format.channels(), format.rate(), Sample::F32, false, period)
    }

    /// Talk to the hardware directly, bypassing the Windows mixer.
    fn exclusive(device: &IMMDevice) -> Result<Render> {
        let format = exclusive_format();
        let pointer = &format as *const _ as *const WAVEFORMATEX;
        let event = Event::new()?; // never signalled: this stream is polled
        let client = Self::activate(device)?;
        let (mut default, mut min) = (0i64, 0i64);
        unsafe {
            win(client.GetDevicePeriod(Some(&mut default), Some(&mut min)), "device period")?;
            let period = min.max(30_000); // 3 ms
            // A roomy 20 ms buffer, of which only two periods are ever filled.
            win(
                client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, 0, 200_000, period, pointer, None),
                "exclusive output",
            )?;
            let frames = (period as u64 * RATE as u64 / 10_000_000) as u32;
            Self::finish(client, event, 4, RATE, Sample::I16, true, frames)
        }
    }

    fn finish(
        client: IAudioClient3,
        event: Event,
        channels: usize,
        rate: u32,
        sample: Sample,
        exclusive: bool,
        period: u32,
    ) -> Result<Render> {
        unsafe {
            if !exclusive {
                win(client.SetEventHandle(event.0), "event handle")?;
            }
            let buffer_frames = win(client.GetBufferSize(), "buffer size")?;
            let service: IAudioRenderClient = win(client.GetService(), "render service")?;
            let period_frames = if period > 0 { period } else { rate / 100 };
            // Exclusive: two 3 ms periods. Shared: one period plus 2 ms of slack.
            let target_frames = if exclusive { period_frames * 2 } else { period_frames + rate / 500 };
            let target_frames = target_frames.min(buffer_frames);
            Ok(Render { client, service, event, channels, rate, sample, exclusive, period_frames, target_frames })
        }
    }

    fn start(&self) -> Result<()> {
        unsafe { win(self.client.Start(), "start") }
    }

    fn period_ms(&self) -> f32 {
        self.period_frames as f32 * 1000.0 / self.rate as f32
    }

    fn latency_ms(&self) -> f32 {
        self.target_frames as f32 * 1000.0 / self.rate as f32
    }

    /// Wait until the device wants data, then let `fill` write frames of floats.
    /// The queue is only topped up to `target_frames`, so data never waits longer.
    fn pump(&self, mut fill: impl FnMut(&mut [f32], usize)) -> Result<()> {
        if self.exclusive {
            thread::sleep(std::time::Duration::from_millis(1));
        } else {
            self.event.wait(200);
        }
        self.top_up(&mut fill)
    }

    fn top_up(&self, fill: &mut impl FnMut(&mut [f32], usize)) -> Result<()> {
        unsafe {
            let queued = win(self.client.GetCurrentPadding(), "padding")?;
            let frames = self.target_frames.saturating_sub(queued);
            if frames == 0 {
                return Ok(());
            }
            let data = win(self.service.GetBuffer(frames), "get buffer")?;
            let count = frames as usize * self.channels;
            match self.sample {
                Sample::F32 => {
                    let out = std::slice::from_raw_parts_mut(data as *mut f32, count);
                    out.fill(0.0);
                    fill(out, self.channels);
                }
                Sample::I16 => {
                    let mut floats = vec![0f32; count];
                    fill(&mut floats, self.channels);
                    let out = std::slice::from_raw_parts_mut(data as *mut i16, count);
                    for (o, f) in out.iter_mut().zip(floats) {
                        *o = (f.clamp(-1.0, 1.0) * 32767.0) as i16;
                    }
                }
            }
            win(self.service.ReleaseBuffer(frames, 0), "release buffer")
        }
    }
}

impl Drop for Render {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

struct Capture {
    client: IAudioClient,
    service: IAudioCaptureClient,
    channels: usize,
    rate: u32,
}

impl Capture {
    /// loopback = record what `device` (a speaker) is playing.
    fn open(device: &IMMDevice, loopback: bool) -> Result<Capture> {
        unsafe {
            let client: IAudioClient = win(device.Activate(CLSCTX_ALL, None), "open capture")?;
            let format = MixFormat::of(&client)?;
            format.check_float()?;
            let flags = if loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };
            win(client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, format.0, None), "start capture")?;
            let service = win(client.GetService::<IAudioCaptureClient>(), "capture service")?;
            win(client.Start(), "start capture")?;
            Ok(Capture { client, service, channels: format.channels(), rate: format.rate() })
        }
    }

    /// Record one program, and the programs it started, whichever speaker it
    /// uses and however loud that is. Needs Windows 10 version 2004.
    fn of_program(id: u32) -> Result<Capture> {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: id,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        // Borrows `params`, so it must never free it: no Drop.
        let mut wrapped = ManuallyDrop::new(PROPVARIANT::default());
        let format = program_format();
        unsafe {
            let inner = &mut *wrapped.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob =
                BLOB { cbSize: size_of_val(&params) as u32, pBlobData: std::ptr::from_mut(&mut params).cast() };
            let done = Arc::new(Event::new()?);
            let handler: IActivateAudioInterfaceCompletionHandler = Opened(done.clone()).into();
            let opening = win(
                ActivateAudioInterfaceAsync(
                    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                    &IAudioClient::IID,
                    Some(&*wrapped),
                    &handler,
                ),
                "record the game",
            )?;
            if !done.wait(3000) {
                // Windows may still be reading them.
                std::mem::forget((params, wrapped));
                return Err("record the game: no answer from Windows".into());
            }
            let (mut result, mut client) = (HRESULT(0), None);
            win(opening.GetActivateResult(&mut result, &mut client), "record the game")?;
            win(result.ok(), "record the game")?;
            let client: IAudioClient = win(client.ok_or_else(windows::core::Error::empty).and_then(|c| c.cast()), "record the game")?;
            let pointer = &format as *const _ as *const WAVEFORMATEX;
            win(
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 0, 0, pointer, None),
                "record the game",
            )?;
            let service = win(client.GetService::<IAudioCaptureClient>(), "capture service")?;
            win(client.Start(), "start capture")?;
            Ok(Capture { client, service, channels: 4, rate: RATE })
        }
    }

    /// Polled every millisecond, like exclusive output, so no late wake-ups.
    fn pump(&self, mut take: impl FnMut(&[f32], usize)) -> Result<()> {
        thread::sleep(std::time::Duration::from_millis(1));
        unsafe {
            while win(self.service.GetNextPacketSize(), "packet size")? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags) = (0u32, 0u32);
                win(self.service.GetBuffer(&mut data, &mut frames, &mut flags, None, None), "read capture")?;
                let count = frames as usize * self.channels;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    take(&vec![0.0; count], self.channels);
                } else {
                    take(std::slice::from_raw_parts(data as *const f32, count), self.channels);
                }
                win(self.service.ReleaseBuffer(frames), "release capture")?;
            }
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Exclusive is fastest, but must not steal a device the user is listening to.
fn open_controller_output(allow_exclusive: bool, container: Option<&str>) -> Result<Render> {
    let device = controller(eRender, container)?;
    if allow_exclusive && device_id(&device) != default_output_id() {
        if let Ok(render) = Render::exclusive(&device) {
            return Ok(render);
        }
    }
    Render::shared(&device)
}

/// Play 48 kHz 4-channel samples on the controller and return when done.
pub fn play(samples: &[[f32; 4]]) -> Result<()> {
    play_on(None, samples)
}

pub fn play_on(container: Option<&str>, samples: &[[f32; 4]]) -> Result<()> {
    init_thread(true);
    let render = Render::shared(&controller(eRender, container)?)?;
    let mut at = 0;
    render.start()?;
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while at < samples.len() && std::time::Instant::now() < limit {
        render.pump(|out, channels| {
            for frame in out.chunks_mut(channels) {
                if let Some(s) = samples.get(at) {
                    for (c, v) in frame.iter_mut().enumerate().take(4) {
                        *v = s[c];
                    }
                    at += 1;
                }
            }
        })?;
    }
    thread::sleep(std::time::Duration::from_millis(40));
    Ok(())
}

/// A sine on the chosen channels, with soft edges so it does not click.
pub fn tone(freq: f32, seconds: f32, channels: &[usize], amplitude: f32) -> Vec<[f32; 4]> {
    let n = (RATE as f32 * seconds) as usize;
    (0..n)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let fade = (t.min((n - 1 - i) as f32 / RATE as f32) / 0.01).min(1.0);
            let v = amplitude * fade * (std::f32::consts::TAU * freq * t).sin();
            let mut frame = [0.0; 4];
            for &c in channels {
                frame[c] = v;
            }
            frame
        })
        .collect()
}

/// Record from the controller microphone (mono, at the device rate = 48 kHz).
pub fn record(seconds: f32, while_recording: impl FnOnce() + Send + 'static) -> Result<Vec<f32>> {
    record_on(None, seconds, while_recording)
}

pub fn record_on(
    container: Option<&str>,
    seconds: f32,
    while_recording: impl FnOnce() + Send + 'static,
) -> Result<Vec<f32>> {
    init_thread(true);
    let capture = Capture::open(&controller(eCapture, container)?, false)?;
    let player = thread::spawn(while_recording);
    let want = (capture.rate as f32 * seconds) as usize;
    let mut mono = Vec::with_capacity(want + 4800);
    let limit = std::time::Instant::now() + std::time::Duration::from_secs_f32(seconds + 2.0);
    while mono.len() < want && std::time::Instant::now() < limit {
        capture.pump(|data, channels| {
            mono.extend(data.chunks(channels).map(|f| f.iter().sum::<f32>() / channels as f32));
        })?;
    }
    let _ = player.join();
    Ok(mono)
}

/// Strength of one frequency in a mono recording (best 4096-sample window).
pub fn level_at(mono: &[f32], freq: f32) -> f32 {
    const N: usize = 4096;
    let mut best = 0f32;
    for start in (0..mono.len().saturating_sub(N)).step_by(N / 2) {
        let (mut re, mut im) = (0f32, 0f32);
        for i in 0..N {
            let hann = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (N - 1) as f32).cos();
            let phase = std::f32::consts::TAU * freq * i as f32 / RATE as f32;
            re += mono[start + i] * hann * phase.cos();
            im += mono[start + i] * hann * phase.sin();
        }
        best = best.max((re * re + im * im).sqrt() / N as f32);
    }
    best
}

// ------------------------------------------------------------ sound haptics --

#[derive(Default)]
pub struct HapticShared {
    ring: Mutex<VecDeque<bt_audio::Frame>>, // speaker L R, haptic L R
    stop: AtomicBool,
    gain: AtomicU32,
    packet: AtomicU32, // largest recording chunk seen, in output frames
    headphones: AtomicBool,
}

/// Windows turns a recording of the speakers down along with their volume. This
/// reads by how much (in decibels), so it can be undone for the controller's
/// speaker, which has a slider of its own.
struct SpeakerVolume(Option<IAudioEndpointVolume>);

impl SpeakerVolume {
    fn of(device: &IMMDevice) -> Self {
        let volume: Option<IAudioEndpointVolume> = unsafe { device.Activate(CLSCTX_ALL, None).ok() };
        // A device with a volume control of its own is recorded before it.
        SpeakerVolume(volume.filter(|v| unsafe { v.QueryHardwareSupport().is_ok_and(|support| support & 1 == 0) }))
    }

    /// How much to amplify the recording to get the sound at full strength.
    fn make_up(&self) -> f32 {
        let decibels = self.0.as_ref().and_then(|v| unsafe { v.GetMasterVolumeLevel().ok() });
        decibels.map_or(1.0, make_up)
    }
}

fn make_up(decibels: f32) -> f32 {
    // Near silence there is nothing left worth amplifying.
    10f32.powf(-decibels / 20.0).clamp(1.0, 32.0)
}

/// Where the PC's sound goes. Changing any of this restarts the streams.
#[derive(Clone, Copy, PartialEq)]
pub struct Route {
    pub bluetooth: bool,
    pub haptics: bool,
    pub speaker: bool,   // Bluetooth only: over USB, Windows has a speaker device
    pub exclusive: bool, // the "Lowest delay" switch
    /// Take only this program's sound (a process ID), not the whole PC's.
    pub program: Option<u32>,
    /// Which pretend controller to hand the sound to, so a new one restarts this.
    pub bridge: Option<usize>,
}

/// Whatever the PC or one game plays, sent on to the controller: bass to the haptic
/// actuators and, over Bluetooth, everything to its speaker.
pub struct SoundHaptics {
    shared: Arc<HapticShared>,
    threads: Vec<JoinHandle<()>>,
    error: Arc<Mutex<Option<String>>>,
    source: String,
    pub route: Route,
    pub period_ms: f32,
}

impl SoundHaptics {
    pub fn start(gain: f32, route: Route, target: Target) -> Result<SoundHaptics> {
        let shared = Arc::new(HapticShared::default());
        shared.gain.store(gain.to_bits(), Ordering::Relaxed);
        let error = Arc::new(Mutex::new(None));
        let source = default_output_id();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<f32>>();

        let spawn = |work: Box<dyn FnOnce(Arc<HapticShared>) -> Result<()> + Send>| {
            let (shared, error) = (shared.clone(), error.clone());
            thread::spawn(move || {
                init_thread(true);
                if let Err(e) = work(shared.clone()) {
                    *error.lock().unwrap() = Some(e);
                }
                shared.stop.store(true, Ordering::Relaxed);
            })
        };

        // Output: feed the actuators from the ring.
        let ready = ready_tx.clone();
        let output = spawn(Box::new(move |shared| {
            if route.bluetooth {
                return send_wireless(&shared, route, &target, &ready);
            }
            let render = match open_controller_output(route.exclusive, target.container.as_deref()) {
                Ok(r) => r,
                Err(e) => {
                    let _ = ready.send(Err(e.clone()));
                    return Err(e);
                }
            };
            render.start()?;
            let _ = ready.send(Ok(render.latency_ms()));
            // The lowest the queue gets over half a second is audio that is
            // only waiting; throw that part away.
            let (mut floor, mut since) = (usize::MAX, 0usize);
            while !shared.stop.load(Ordering::Relaxed) {
                let gain = f32::from_bits(shared.gain.load(Ordering::Relaxed));
                render.pump(|out, channels| {
                    let mut ring = shared.ring.lock().unwrap();
                    let frames = out.len() / channels;
                    // Never let audio pile up: one recording chunk, one output
                    // period and 2 ms of slack for timing wobble is all it holds.
                    let packet = shared.packet.load(Ordering::Relaxed) as usize;
                    let keep = packet + frames + (RATE / 500) as usize;
                    if ring.len() > keep {
                        let extra = ring.len() - keep;
                        ring.drain(..extra);
                    }
                    for frame in out.chunks_mut(channels) {
                        if let Some(s) = ring.pop_front() {
                            frame[2] = (s[2] * gain).clamp(-1.0, 1.0);
                            frame[3] = (s[3] * gain).clamp(-1.0, 1.0);
                        }
                    }
                    floor = floor.min(ring.len());
                    since += frames;
                    if since >= RATE as usize / 2 {
                        let spare = floor.saturating_sub(RATE as usize / 500);
                        let spare = spare.min(ring.len());
                        ring.drain(..spare);
                        (floor, since) = (usize::MAX, 0);
                    }
                })?;
            }
            Ok(())
        }));

        // Input: record the PC's speakers or just the game, keep the bass.
        let ready = ready_tx;
        let input = spawn(Box::new(move |shared| {
            let device = default_output()?;
            // A silent stream with the smallest period makes the Windows mixer
            // run that fast, so the recording below arrives in small pieces.
            // (One program's sound always comes in pieces of 10 ms.)
            let pacer = route.program.is_none().then(|| Render::shared(&device).ok()).flatten();
            if let Some(p) = &pacer {
                p.start()?;
            }
            let opened = match route.program {
                Some(id) => Capture::of_program(id),
                None => Capture::open(&device, true),
            };
            let capture = match opened {
                Ok(c) => c,
                Err(e) => {
                    let _ = ready.send(Err(e.clone()));
                    return Err(e);
                }
            };
            // What a game plays to the pretend controller is in the recording too, with
            // its vibration in the back pair. That must not turn into sound; otherwise
            // the back pair is surround sound worth hearing.
            let surround = route.program.is_some() && route.bridge.is_none();
            let _ = ready.send(Ok(pacer.as_ref().map_or(10.0, Render::period_ms)));
            let capture_rate = capture.rate;
            let mut low = LowPass::new(160.0, capture.rate);
            let mut resample = Resampler::new(capture.rate, RATE);
            let volume = SpeakerVolume::of(&device);
            let (mut loud, mut look_at) = (1.0, std::time::Instant::now());
            while !shared.stop.load(Ordering::Relaxed) {
                if std::time::Instant::now() >= look_at {
                    look_at = std::time::Instant::now() + std::time::Duration::from_millis(200);
                    // Headphones are left as they were: they sit right on your ears.
                    // One program is recorded before the Windows volume, so there it is the reverse.
                    loud = match (route.program, shared.headphones.load(Ordering::Relaxed)) {
                        (None, true) | (Some(_), false) => 1.0,
                        (None, false) => volume.make_up(),
                        (Some(_), true) => 1.0 / volume.make_up(),
                    };
                }
                if let Some(p) = &pacer {
                    p.top_up(&mut |_, _| {})?;
                }
                capture.pump(|data, channels| {
                    let mut ring = shared.ring.lock().unwrap();
                    let chunk = data.len() / channels * RATE as usize / capture_rate as usize;
                    shared.packet.fetch_max(chunk as u32, Ordering::Relaxed);
                    for frame in data.chunks(channels) {
                        let mut stereo = [frame[0], frame[(channels > 1) as usize]];
                        if surround {
                            (stereo[0], stereo[1]) = (stereo[0] + frame[2], stereo[1] + frame[3]);
                        }
                        let bass = low.apply(stereo);
                        let heard = stereo.map(|v| (v * loud).clamp(-1.0, 1.0));
                        resample.push([heard[0], heard[1], bass[0], bass[1]], |s| ring.push_back(s));
                    }
                    let excess = ring.len().saturating_sub(RATE as usize / 10);
                    ring.drain(..excess);
                })?;
            }
            Ok(())
        }));

        let mut haptics = SoundHaptics { shared, threads: vec![output, input], error, source, route, period_ms: 0.0 };
        let mut period: f32 = 0.0;
        let (mut ready, started) = (0, std::time::Instant::now());
        while ready < 2 {
            match ready_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(Ok(ms)) => (period, ready) = (period + ms, ready + 1),
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    // A side that gave up without reporting has left its reason here.
                    if let Some(e) = haptics.error.lock().unwrap().clone() {
                        return Err(e);
                    }
                    if started.elapsed().as_secs() >= 5 {
                        return Err("audio did not start".into());
                    }
                }
            }
        }
        haptics.period_ms = period;
        Ok(haptics)
    }

    pub fn set_gain(&self, gain: f32) {
        self.shared.gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    /// Which wireless output to use: the headphone jack or the speaker.
    pub fn set_headphones(&self, plugged_in: bool) {
        self.shared.headphones.store(plugged_in, Ordering::Relaxed);
    }

    /// Why it must be restarted, if it must.
    pub fn failed(&self) -> Option<String> {
        if let Some(e) = self.error.lock().unwrap().clone() {
            return Some(e);
        }
        (default_output_id() != self.source).then(|| "default speakers changed".into())
    }
}

impl Drop for SoundHaptics {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// The Bluetooth version of the output thread.
fn send_wireless(
    shared: &HapticShared,
    route: Route,
    target: &Target,
    ready: &std::sync::mpsc::Sender<Result<f32>>,
) -> Result<()> {
    let opened = crate::device::hid().and_then(|mut api| SoundPipe::open(&mut api, Some(&target.path)));
    let mut pipe = match opened {
        Ok(pipe) => pipe,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    let _ = ready.send(Ok(bt_audio::PERIOD.as_secs_f32() * 1000.0));
    // Blocks in a row with nothing to feel or hear. The radio is shared and the
    // link drops easily, so after half a second of that nothing is sent.
    let quiet = std::cell::Cell::new(0u32);
    let next = |behind: usize| {
        if shared.stop.load(Ordering::Relaxed) {
            return None;
        }
        let gain = f32::from_bits(shared.gain.load(Ordering::Relaxed));
        let mut block = vec![[0.0; 4]; bt_audio::BLOCK];
        let mut ring = shared.ring.lock().unwrap();
        let keep = shared.packet.load(Ordering::Relaxed) as usize + bt_audio::BLOCK + (RATE / 500) as usize + behind;
        let extra = ring.len().saturating_sub(keep);
        ring.drain(..extra);
        for frame in &mut block {
            let Some(s) = ring.pop_front() else { break };
            if route.speaker {
                (frame[0], frame[1]) = (s[0], s[1]);
            }
            if route.haptics {
                frame[2] = (s[2] * gain).clamp(-1.0, 1.0);
                frame[3] = (s[3] * gain).clamp(-1.0, 1.0);
            }
        }
        quiet.set(if audible(&block) { 0 } else { quiet.get().saturating_add(1) });
        let speaker = route.speaker.then(|| shared.headphones.load(Ordering::Relaxed));
        Some((block, speaker))
    };
    if let Some(bridge) = &target.bridge {
        // It is already sending to this controller: hand it the sound to mix in.
        let mut pace = bt_audio::Pace::new();
        while let Some((block, _)) = next(pace.behind()) {
            if quiet.get() < QUIET_BLOCKS {
                bridge.mirror(&block);
            }
            pace.wait();
        }
        return Ok(());
    }
    let buffer = if route.exclusive { bt_audio::LOWEST_DELAY } else { bt_audio::SAFE_DELAY };
    bt_audio::stream(buffer, next, |report| if quiet.get() < QUIET_BLOCKS { pipe.send(report) } else { Ok(()) })
}

/// About half a second of Bluetooth blocks.
const QUIET_BLOCKS: u32 = 47;

/// Would the controller do anything with this? The actuators take 8 bits, so
/// anything under half a step is silence to them.
fn audible(block: &[[f32; 4]]) -> bool {
    block.iter().any(|f| f[0].abs().max(f[1].abs()) > 0.0005 || f[2].abs().max(f[3].abs()) > 0.004)
}

pub(crate) struct LowPass {
    a: f32,
    y: [f32; 2],
}
impl LowPass {
    pub(crate) fn new(cutoff: f32, rate: u32) -> Self {
        LowPass { a: 1.0 - (-std::f32::consts::TAU * cutoff / rate as f32).exp(), y: [0.0; 2] }
    }
    pub(crate) fn apply(&mut self, x: [f32; 2]) -> [f32; 2] {
        for c in 0..2 {
            self.y[c] += self.a * (x[c] - self.y[c]);
        }
        self.y
    }
}

/// Linear resampling; bass content makes anything fancier pointless.
struct Resampler {
    step: f64,
    pos: f64,
    last: [f32; 4],
}
impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Resampler { step: from as f64 / to as f64, pos: 0.0, last: [0.0; 4] }
    }
    fn push(&mut self, s: [f32; 4], mut out: impl FnMut([f32; 4])) {
        while self.pos < 1.0 {
            let t = self.pos as f32;
            out(std::array::from_fn(|c| self.last[c] + (s[c] - self.last[c]) * t));
            self.pos += self.step;
        }
        self.pos -= 1.0;
        self.last = s;
    }
}

/// Print what each relevant device allows (used by `DualSenseHub audio-info`).
pub fn describe() -> Result<()> {
    init_thread(false);
    let list = [
        ("controller speaker", controller(eRender, None)),
        ("default speakers", default_output()),
    ];
    for (label, device) in list {
        let device = match device {
            Ok(device) => device,
            Err(e) => {
                println!("{label}: {e}");
                continue;
            }
        };
        println!("{label}: {}", friendly_name(&device));
        // What "Feel any game or music" does with the PC's speakers.
        match Capture::open(&device, true) {
            Ok(c) => println!("  recording it: ok, {} ch, {} Hz", c.channels, c.rate),
            Err(e) => println!("  recording it: {e}"),
        }
        match Render::shared(&device) {
            Ok(r) => println!("  shared:    {:.2} ms period, {} ch, {} Hz", r.period_ms(), r.channels, r.rate),
            Err(e) => println!("  shared:    {e}"),
        }
        match Render::exclusive(&device) {
            Ok(r) => println!("  exclusive: {:.2} ms period, {:.0} ms queued", r.period_ms(), r.latency_ms()),
            Err(e) => println!("  exclusive: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_uses_only_the_asked_channels() {
        let t = tone(100.0, 0.1, &[2], 1.0);
        assert_eq!(t.len(), 4800);
        assert!(t.iter().all(|f| f[0] == 0.0 && f[3] == 0.0));
        assert!(t.iter().any(|f| f[2].abs() > 0.9));
    }

    #[test]
    fn resampler_keeps_the_ratio() {
        let mut r = Resampler::new(44_100, 48_000);
        let mut n = 0;
        for _ in 0..44_100 {
            r.push([0.0; 4], |_| n += 1);
        }
        assert!((n as i32 - 48_000).abs() <= 1, "{n}");
    }

    #[test]
    fn only_real_sound_is_sent_over_the_air() {
        assert!(!audible(&[[0.0; 4]; 8]));
        assert!(!audible(&[[0.0002, 0.0, 0.003, 0.0]]));
        assert!(audible(&[[0.0; 4], [0.0, 0.01, 0.0, 0.0]]));
        assert!(audible(&[[0.0, 0.0, 0.0, -0.05]]));
    }

    #[test]
    fn the_speaker_volume_is_undone() {
        assert_eq!(make_up(0.0), 1.0);
        assert!((make_up(-20.0) - 10.0).abs() < 0.01);
        assert_eq!(make_up(-96.0), 32.0);
    }

    /// Plays a very faint tone here and records this program alone.
    #[test]
    #[ignore]
    fn records_one_program_only() {
        init_thread(true);
        let strength = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len().max(1) as f32).sqrt();
        for (label, device) in [("default", default_output()), ("controller", controller(eRender, None))] {
            let Ok(device) = device else { continue };
            let render = Render::shared(&device).unwrap();
            render.start().unwrap();
            println!("{label}: {} ch, make-up {}", render.channels, SpeakerVolume::of(&device).make_up());
            // DS5_PID = a running game to listen to.
            let other = std::env::var("DS5_PID").ok().and_then(|id| id.parse().ok()).unwrap_or(4);
            for (who, id) in [("me", std::process::id()), ("another", other)] {
                for used in [0, 2] {
                    let capture = match Capture::of_program(id) {
                        Ok(c) => c,
                        Err(e) => {
                            println!("  {who}: {e}");
                            continue;
                        }
                    };
                    let (mut heard, mut chunks, mut at) = (vec![Vec::new(); 4], Vec::new(), 0u32);
                    let end = std::time::Instant::now() + std::time::Duration::from_millis(800);
                    while std::time::Instant::now() < end {
                        render
                            .top_up(&mut |out, channels| {
                                for f in out.chunks_mut(channels) {
                                    let v = 0.002 * (std::f32::consts::TAU * 1000.0 * at as f32 / 48_000.0).sin();
                                    at += 1;
                                    for c in used..(used + 2).min(channels) {
                                        f[c] = v;
                                    }
                                }
                            })
                            .unwrap();
                        capture
                            .pump(|data, channels| {
                                chunks.push(data.len() / channels);
                                for f in data.chunks(channels) {
                                    (0..4).for_each(|c| heard[c].push(f[c]));
                                }
                            })
                            .unwrap();
                    }
                    let levels: Vec<f32> = heard.iter().map(|h| strength(&h[h.len() / 2..]) * 2f32.sqrt()).collect();
                    println!("  {who}, tone on {used}+: {levels:.5?}, {} chunks of {:?}", chunks.len(), chunks.last());
                }
            }
        }
    }

    #[test]
    fn level_finds_the_tone() {
        let mono: Vec<f32> = tone(1500.0, 0.2, &[0], 0.8).iter().map(|f| f[0]).collect();
        assert!(level_at(&mono, 1500.0) > 20.0 * level_at(&mono, 4000.0));
    }
}
