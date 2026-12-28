//! Open a DualSense over USB or Bluetooth and talk to it.

use std::ffi::{CStr, CString};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use hidapi::{BusType, HidApi, HidDevice};
use serde_json::{json, Value};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_Device_IDW, CM_Get_Device_Interface_PropertyW, CM_Get_Parent,
    CM_Locate_DevNodeW, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
};
use windows::Win32::Devices::Properties::{DEVPKEY_Device_ContainerId, DEVPKEY_Device_InstanceId, DEVPROPTYPE};

use crate::protocol::{self as p, Calibration, Output, State};

pub struct DualSense {
    dev: HidDevice,
    pub bluetooth: bool,
    pub name: &'static str,
    cal: Calibration,
    seq: u8,
}

type Result<T> = std::result::Result<T, String>;

fn text<T>(r: hidapi::HidResult<T>) -> Result<T> {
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
