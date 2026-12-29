//! Open a DualSense over USB or Bluetooth and talk to it.

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};

use hidapi::{BusType, HidApi, HidDevice};
use serde_json::{json, Value};
use windows::core::{GUID, PCSTR, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_Device_IDW, CM_Get_Device_Interface_PropertyW, CM_Get_Parent,
    CM_Locate_DevNodeW, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
};
use windows::Win32::Devices::Properties::{DEVPKEY_Device_ContainerId, DEVPKEY_Device_InstanceId, DEVPROPTYPE};
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    CreateFileA, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::protocol::{self as p, Calibration, Output, State};

pub struct DualSense {
    dev: HidDevice,
    pub bluetooth: bool,
    pub name: &'static str,
    cal: Calibration,
    seq: u8,
}

type Result<T> = std::result::Result<T, String>;

fn text<T, E: std::fmt::Display>(r: std::result::Result<T, E>) -> Result<T> {
    r.map_err(|e| e.to_string())
}

/// The program's one HID context. It starts without listing anything, so a slow
/// gadget elsewhere on the PC (a USB sound box took 10 seconds to say its name)
/// cannot hold up the controller.
pub fn hid() -> Result<MutexGuard<'static, HidApi>> {
    static HID: OnceLock<Result<Mutex<HidApi>>> = OnceLock::new();
    let api = HID.get_or_init(|| {
        HidApi::disable_device_discovery();
        text(HidApi::new()).map(Mutex::new)
    });
    match api {
        Ok(api) => Ok(api.lock().unwrap_or_else(PoisonError::into_inner)),
        Err(e) => Err(e.clone()),
    }
}

/// A controller Windows lists.
pub struct Found {
    pub path: CString,
    pub bluetooth: bool,
    pub name: &'static str,
}

/// Every connected pad, Bluetooth first: a controller on both links plays sound
/// only over Bluetooth and ignores what comes down the cable.
pub fn list(api: &mut HidApi) -> Vec<Found> {
    // Only Sony devices get asked for their details.
    let _ = api.reset_devices();
    let _ = api.add_devices(p::SONY_VID, 0);
    let mut pads: Vec<_> = api
        .device_list()
        .filter(|d| d.vendor_id() == p::SONY_VID)
        .filter_map(|d| {
            // Our own pretend wired controller is not another controller.
            if !matches!(d.bus_type(), BusType::Bluetooth) && is_pretend(d.path()) {
                return None;
            }
            let name = p::PIDS.iter().find(|(id, _)| *id == d.product_id())?.1;
            Some(Found { path: d.path().to_owned(), bluetooth: matches!(d.bus_type(), BusType::Bluetooth), name })
        })
        .collect();
    pads.sort_by_key(|pad| !pad.bluetooth);
    pads
}

/// Is this a software-made USB device? Its family tree starts at a "ROOT"
/// entry (the USB/IP driver's pretend port), real hardware's at PCI or ACPI.
fn is_pretend(path: &CStr) -> bool {
    let Some(instance) = interface_instance(path) else { return false };
    unsafe {
        let mut node = 0u32;
        if CM_Locate_DevNodeW(&mut node, PCWSTR(instance.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS {
            return false;
        }
        for _ in 0..8 {
            let mut parent = 0u32;
            if CM_Get_Parent(&mut parent, node, 0) != CR_SUCCESS {
                break;
            }
            node = parent;
            let mut id = [0u16; 400];
            if CM_Get_Device_IDW(node, &mut id, 0) != CR_SUCCESS {
                break;
            }
            if String::from_utf16_lossy(&id).starts_with("ROOT\\USB") {
                return true;
            }
        }
    }
    false
}

/// The name Windows (and HidHide) knows one controller by, from its HID path.
pub fn instance_id(path: &CStr) -> Option<String> {
    let id = interface_instance(path)?;
    let length = id.iter().position(|&c| c == 0).unwrap_or(id.len());
    Some(String::from_utf16_lossy(&id[..length]))
}

fn interface_instance(path: &CStr) -> Option<[u16; 400]> {
    let path: Vec<u16> = path.to_str().ok()?.encode_utf16().chain([0]).collect();
    let mut kind = DEVPROPTYPE::default();
    let mut instance = [0u16; 400];
    let mut size = std::mem::size_of_val(&instance) as u32;
    let found = unsafe {
        CM_Get_Device_Interface_PropertyW(
            PCWSTR(path.as_ptr()), &DEVPKEY_Device_InstanceId, &mut kind,
            Some(instance.as_mut_ptr().cast()), &mut size, 0,
        )
    };
    (found == CR_SUCCESS).then_some(instance)
}

/// The ID Windows shares between all parts of one physical device, so the
/// right sound card can be picked when several controllers are plugged in.
pub fn container_id(path: &CStr) -> Option<String> {
    let instance = interface_instance(path)?;
    let mut kind = DEVPROPTYPE::default();
    unsafe {
        let mut node = 0u32;
        if CM_Locate_DevNodeW(&mut node, PCWSTR(instance.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS {
            return None;
        }
        let mut id = GUID::zeroed();
        let mut size = std::mem::size_of::<GUID>() as u32;
        let found = CM_Get_DevNode_PropertyW(
            node, &DEVPKEY_Device_ContainerId, &mut kind, Some((&mut id as *mut GUID).cast()), &mut size, 0,
        );
        (found == CR_SUCCESS).then(|| format!("{id:?}"))
    }
}

impl DualSense {
    /// The first controller (used by the self-test).
    pub fn open(api: &mut HidApi) -> Result<DualSense> {
        let found = list(api)
            .into_iter()
            .next()
            .ok_or("No DualSense found. Plug it in, or pair it over Bluetooth.")?;
        DualSense::open_found(api, &found)
    }

    pub fn open_found(api: &HidApi, found: &Found) -> Result<DualSense> {
        let dev = text(api.open_path(&found.path))?;
        let (bluetooth, name) = (found.bluetooth, found.name);
        let mut pad = DualSense { dev, bluetooth, name, cal: Calibration::default(), seq: 0 };
        // Reading calibration also switches a Bluetooth pad to full reports.
        pad.cal = Calibration::from_report(&pad.feature(0x05, 41)?);
        if bluetooth {
            let report = p::bt_report(&p::bt_lightbar_release(), pad.next_seq());
            pad.write(&report)?;
        }
        Ok(pad)
    }

    /// A second handle to a wireless pad, only for sending audio reports.
    /// Without a path, the first wireless pad.
    pub fn open_writer(api: &mut HidApi, path: Option<&CStr>) -> Result<DualSense> {
        let found = list(api)
            .into_iter()
            .find(|pad| pad.bluetooth && path.is_none_or(|p| p == pad.path.as_c_str()))
            .ok_or("No DualSense on Bluetooth.")?;
        let dev = text(api.open_path(&found.path))?;
        Ok(DualSense { dev, bluetooth: true, name: found.name, cal: Calibration::default(), seq: 0 })
    }

    pub fn write_report(&self, report: &[u8]) -> Result<()> {
        self.write(report)
    }

    fn feature(&self, id: u8, len: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        buf[0] = id;
        let n = text(self.dev.get_feature_report(&mut buf))?;
        buf.truncate(n);
        Ok(buf)
    }

    fn next_seq(&mut self) -> u8 {
        self.seq = (self.seq + 1) & 0x0F;
        self.seq
    }

    fn write(&self, report: &[u8]) -> Result<()> {
        text(self.dev.write(report))?;
        Ok(())
    }

    pub fn send(&mut self, output: &Output) -> Result<()> {
        self.send_common(output.common())
    }

    pub fn send_common(&mut self, common: [u8; p::COMMON_LEN]) -> Result<()> {
        let report =
            if self.bluetooth { p::bt_report(&common, self.next_seq()) } else { p::usb_report(&common) };
        self.write(&report)
    }

    /// The next raw input report; 0 bytes if nothing arrived in time.
    pub fn read_raw(&self, buf: &mut [u8], timeout_ms: i32) -> Result<usize> {
        text(self.dev.read_timeout(buf, timeout_ms))
    }

    /// The feature reports a game may ask a wired controller for, as read here.
    pub fn features(&self) -> Vec<(u8, Vec<u8>)> {
        [(0x05, 41), (0x09, 20), (0x20, 64)]
            .into_iter()
            .filter_map(|(id, len)| Some((id, self.feature(id, len).ok()?)))
            .collect()
    }

    /// Understand a raw input report; None if it holds something else.
    pub fn parse(&self, report: &[u8]) -> Option<State> {
        p::input_payload(report, self.bluetooth).map(|payload| p::parse_input(payload, &self.cal))
    }

    /// The next input report, or None if nothing valid arrived in time.
    pub fn read(&self, timeout_ms: i32) -> Result<Option<State>> {
        let mut buf = [0u8; 128];
        let n = text(self.dev.read_timeout(&mut buf, timeout_ms))?;
        Ok(p::input_payload(&buf[..n], self.bluetooth).map(|payload| p::parse_input(payload, &self.cal)))
    }

    pub fn info(&self) -> Result<Value> {
        let fw = self.feature(0x20, 64)?;
        let pair = self.feature(0x09, 20)?;
        if fw.len() < 46 || pair.len() < 7 {
            return Err("short information report".into());
        }
        let le32 = |at: usize| u32::from_le_bytes([fw[at], fw[at + 1], fw[at + 2], fw[at + 3]]);
        let mac: Vec<String> = pair[1..7].iter().rev().map(|b| format!("{b:02X}")).collect();
        Ok(json!({
            "model": self.name,
            "link": if self.bluetooth { "Bluetooth" } else { "USB" },
            "mac": mac.join(":"),
            "firmware_built": String::from_utf8_lossy(&fw[1..20]),
            "hardware_version": format!("0x{:08X}", le32(24)),
            "firmware_version": format!("0x{:08X}", le32(28)),
            "update_version": format!("0x{:04X}", u16::from_le_bytes([fw[44], fw[45]])),
        }))
    }
}

// ---------------------------------------------------------------- courier ----

type Common = [u8; p::COMMON_LEN];

#[derive(Default)]
struct Mail {
    waiting: VecDeque<Common>,
    closed: bool,
}

impl Mail {
    /// A newer order for the same parts takes the place of one still waiting.
    fn add(&mut self, order: Common) {
        let parts = |c: &Common| (c[0], c[1], c[38]);
        match self.waiting.back_mut() {
            Some(last) if parts(last) == parts(&order) => *last = order,
            _ => self.waiting.push_back(order),
        }
        if self.waiting.len() > 16 {
            self.waiting.pop_front();
        }
    }
}

/// Delivers lights, triggers and rumble to a wireless pad on a thread of its own.
/// A busy radio can hold one up for a good while, and whoever reads the buttons
/// must never wait for that: a button let go meanwhile would seem held down.
pub struct Courier {
    mail: Arc<(Mutex<Mail>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Courier {
    pub fn new(mut pad: DualSense) -> Courier {
        let mail: Arc<(Mutex<Mail>, Condvar)> = Default::default();
        let inbox = mail.clone();
        let thread = thread::spawn(move || loop {
            let order = {
                let guard = inbox.0.lock().unwrap_or_else(PoisonError::into_inner);
                let mut guard = inbox
                    .1
                    .wait_while(guard, |m| m.waiting.is_empty() && !m.closed)
                    .unwrap_or_else(PoisonError::into_inner);
                match guard.waiting.pop_front() {
                    Some(order) => order,
                    None => return, // closed, and everything is delivered
                }
            };
            // If the pad has gone, the thread that reads it notices.
            let _ = pad.send_common(order);
        });
        Courier { mail, thread: Some(thread) }
    }

    pub fn send(&self, order: Common) {
        self.mail.0.lock().unwrap_or_else(PoisonError::into_inner).add(order);
        self.mail.1.notify_one();
    }
}

impl Drop for Courier {
    fn drop(&mut self) {
        self.mail.0.lock().unwrap_or_else(PoisonError::into_inner).closed = true;
        self.mail.1.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ------------------------------------------------------------- sound pipe ----

/// Windows wants every report to a wireless pad at the size of its longest one.
const LONGEST_REPORT: usize = 547;
/// Reports that may be on their way at once: about 85 ms of sound.
const ON_THE_WAY: usize = 8;

struct Slot {
    data: [u8; LONGEST_REPORT],
    state: OVERLAPPED,
    busy: bool,
}

/// Sends sound to a wireless pad without waiting for each report to arrive. The
/// radio often holds one for 20 ms, twice the time a report lasts, so sending
/// them one by one falls behind even though the link has room for all of them.
pub struct SoundPipe {
    file: HANDLE,
    // Boxed: Windows writes to a slot while its report is on the way.
    slots: Vec<Box<Slot>>,
    next: usize,
}

// The handle and the slots are only ever used by the thread that owns the pipe.
unsafe impl Send for SoundPipe {}

impl SoundPipe {
    /// Without a path, the first wireless pad.
    pub fn open(api: &mut HidApi, path: Option<&CStr>) -> Result<SoundPipe> {
        let found = list(api)
            .into_iter()
            .find(|pad| pad.bluetooth && path.is_none_or(|p| p == pad.path.as_c_str()))
            .ok_or("No DualSense on Bluetooth.")?;
        let file = text(unsafe {
            CreateFileA(
                PCSTR(found.path.as_ptr().cast()),
                GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        })?;
        let mut pipe = SoundPipe { file, slots: Vec::new(), next: 0 };
        for _ in 0..ON_THE_WAY {
            let event = text(unsafe { CreateEventW(None, true, false, None) })?;
            let state = OVERLAPPED { hEvent: event, ..Default::default() };
            pipe.slots.push(Box::new(Slot { data: [0; LONGEST_REPORT], state, busy: false }));
        }
        Ok(pipe)
    }

    /// Wait until the report in this slot has gone out.
    fn finish(&mut self, slot: usize, ms: u32) -> Result<()> {
        let (file, slot) = (self.file, &mut *self.slots[slot]);
        if !slot.busy {
            return Ok(());
        }
        let mut sent = 0;
        unsafe {
            let mut done = GetOverlappedResultEx(file, &slot.state, &mut sent, ms, false);
            if WaitForSingleObject(slot.state.hEvent, 0) != WAIT_OBJECT_0 {
                // Stuck: take it back, so the slot is really free afterwards.
                let _ = CancelIoEx(file, Some(&slot.state));
                done = GetOverlappedResult(file, &slot.state, &mut sent, true);
            }
            slot.busy = false;
            text(done)
        }
    }

    /// Send a report on its way, in order. Only waits when too many still are.
    pub fn send(&mut self, report: &[u8]) -> Result<()> {
        let at = self.next;
        self.next = (at + 1) % ON_THE_WAY;
        self.finish(at, 1000)?;
        let (file, slot) = (self.file, &mut *self.slots[at]);
        let n = report.len().min(LONGEST_REPORT);
        slot.data[..n].copy_from_slice(&report[..n]);
        slot.data[n..].fill(0);
        let started = unsafe { WriteFile(file, Some(&slot.data), None, Some(&mut slot.state)) };
        match started {
            Err(e) if e.code() != ERROR_IO_PENDING.to_hresult() => text(Err(e)),
            _ => {
                slot.busy = true;
                Ok(())
            }
        }
    }
}

impl Drop for SoundPipe {
    fn drop(&mut self) {
        for i in 0..self.slots.len() {
            let _ = self.finish((self.next + i) % self.slots.len(), 200);
        }
        unsafe {
            for slot in &self.slots {
                let _ = CloseHandle(slot.state.hEvent);
            }
            let _ = CloseHandle(self.file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_order_replaces_only_its_own_kind() {
        let order = |parts: u8, value: u8| {
            let mut c = [0u8; p::COMMON_LEN];
            (c[0], c[2]) = (parts, value);
            c
        };
        let mut mail = Mail::default();
        // Rumble on and off again, then triggers: the last rumble still arrives.
        for (parts, value) in [(3, 200), (3, 90), (3, 0), (4, 1), (3, 5)] {
            mail.add(order(parts, value));
        }
        assert_eq!(mail.waiting, [order(3, 0), order(4, 1), order(3, 5)]);
    }
}
