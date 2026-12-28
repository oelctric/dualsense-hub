//! What a wired DualSense tells Windows about itself, and the USB/IP messages
//! that carry it. Descriptor bytes match the public dumps of a real controller
//! (arpan2711/dualsense-bluetooth-as-usb, MIT).

use std::io::{self, Read, Write};

pub const DEVICE: [u8; 18] = [
    0x12, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x40, 0x4c, 0x05, 0xe6, 0x0c, 0x00, 0x01, 0x01, 0x02, 0x00, 0x01,
];

/// Audio control, 4-channel speaker/haptics out, 2-channel microphone in, and the gamepad.
pub const CONFIG: [u8; 227] = [
    0x09, 0x02, 0xe3, 0x00, 0x04, 0x01, 0x00, 0xc0, 0xfa, 0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01,
    0x00, 0x00, 0x0a, 0x24, 0x01, 0x00, 0x01, 0x49, 0x00, 0x02, 0x01, 0x02, 0x0c, 0x24, 0x02, 0x01,
    0x01, 0x01, 0x06, 0x04, 0x33, 0x00, 0x00, 0x00, 0x0c, 0x24, 0x06, 0x02, 0x01, 0x01, 0x03, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x09, 0x24, 0x03, 0x03, 0x01, 0x03, 0x04, 0x02, 0x00, 0x0c, 0x24, 0x02,
    0x04, 0x02, 0x04, 0x03, 0x02, 0x03, 0x00, 0x00, 0x00, 0x09, 0x24, 0x06, 0x05, 0x04, 0x01, 0x03,
    0x00, 0x00, 0x09, 0x24, 0x03, 0x06, 0x01, 0x01, 0x01, 0x05, 0x00, 0x09, 0x04, 0x01, 0x00, 0x00,
    0x01, 0x02, 0x00, 0x00, 0x09, 0x04, 0x01, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x07, 0x24, 0x01,
    0x01, 0x01, 0x01, 0x00, 0x0b, 0x24, 0x02, 0x01, 0x04, 0x02, 0x10, 0x01, 0x80, 0xbb, 0x00, 0x09,
    0x05, 0x01, 0x09, 0x88, 0x01, 0x04, 0x00, 0x00, 0x07, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00, 0x09,
    0x04, 0x02, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x09, 0x04, 0x02, 0x01, 0x01, 0x01, 0x02, 0x00,
    0x00, 0x07, 0x24, 0x01, 0x06, 0x01, 0x01, 0x00, 0x0b, 0x24, 0x02, 0x01, 0x02, 0x02, 0x10, 0x01,
    0x80, 0xbb, 0x00, 0x09, 0x05, 0x82, 0x05, 0xc4, 0x00, 0x04, 0x00, 0x00, 0x07, 0x25, 0x01, 0x00,
    0x00, 0x00, 0x00, 0x09, 0x04, 0x03, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x09, 0x21, 0x11, 0x01,
    0x00, 0x01, 0x22, 0x21, 0x01, 0x07, 0x05, 0x84, 0x03, 0x40, 0x00, 0x06, 0x07, 0x05, 0x03, 0x03,
    0x40, 0x00, 0x06,
];

/// Where the gamepad's HID descriptor sits inside `CONFIG`.
pub const HID_AT: usize = 227 - 23;

pub const REPORT: [u8; 289] = [
    0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, 0x85, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x09, 0x35,
    0x09, 0x33, 0x09, 0x34, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x06, 0x81, 0x02, 0x06,
    0x00, 0xff, 0x09, 0x20, 0x95, 0x01, 0x81, 0x02, 0x05, 0x01, 0x09, 0x39, 0x15, 0x00, 0x25, 0x07,
    0x35, 0x00, 0x46, 0x3b, 0x01, 0x65, 0x14, 0x75, 0x04, 0x95, 0x01, 0x81, 0x42, 0x65, 0x00, 0x05,
    0x09, 0x19, 0x01, 0x29, 0x0f, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x0f, 0x81, 0x02, 0x06,
    0x00, 0xff, 0x09, 0x21, 0x95, 0x0d, 0x81, 0x02, 0x06, 0x00, 0xff, 0x09, 0x22, 0x15, 0x00, 0x26,
    0xff, 0x00, 0x75, 0x08, 0x95, 0x34, 0x81, 0x02, 0x85, 0x02, 0x09, 0x23, 0x95, 0x2f, 0x91, 0x02,
    0x85, 0x05, 0x09, 0x33, 0x95, 0x28, 0xb1, 0x02, 0x85, 0x08, 0x09, 0x34, 0x95, 0x2f, 0xb1, 0x02,
    0x85, 0x09, 0x09, 0x24, 0x95, 0x13, 0xb1, 0x02, 0x85, 0x0a, 0x09, 0x25, 0x95, 0x1a, 0xb1, 0x02,
    0x85, 0x0b, 0x09, 0x41, 0x95, 0x29, 0xb1, 0x02, 0x85, 0x0c, 0x09, 0x42, 0x95, 0x29, 0xb1, 0x02,
    0x85, 0x20, 0x09, 0x26, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0x21, 0x09, 0x27, 0x95, 0x04, 0xb1, 0x02,
    0x85, 0x22, 0x09, 0x40, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0x80, 0x09, 0x28, 0x95, 0x3f, 0xb1, 0x02,
    0x85, 0x81, 0x09, 0x29, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0x82, 0x09, 0x2a, 0x95, 0x09, 0xb1, 0x02,
    0x85, 0x83, 0x09, 0x2b, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0x84, 0x09, 0x2c, 0x95, 0x3f, 0xb1, 0x02,
    0x85, 0x85, 0x09, 0x2d, 0x95, 0x02, 0xb1, 0x02, 0x85, 0xa0, 0x09, 0x2e, 0x95, 0x01, 0xb1, 0x02,
    0x85, 0xe0, 0x09, 0x2f, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xf0, 0x09, 0x30, 0x95, 0x3f, 0xb1, 0x02,
    0x85, 0xf1, 0x09, 0x31, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xf2, 0x09, 0x32, 0x95, 0x0f, 0xb1, 0x02,
    0x85, 0xf4, 0x09, 0x35, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xf5, 0x09, 0x36, 0x95, 0x03, 0xb1, 0x02,
    0xc0,
];

/// String descriptor `index`, or None to refuse.
pub fn string(index: u8) -> Option<Vec<u8>> {
    let text = match index {
        0 => return Some(vec![4, 3, 0x09, 0x04]), // US English
        1 => "Sony Interactive Entertainment",
        2 => "DualSense Wireless Controller",
        _ => return None,
    };
    let mut out = vec![2 + 2 * text.len() as u8, 3];
    out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    Some(out)
}

// ---------------------------------------------------------------- USB/IP ----

pub const BUS_ID: &str = "1-1";
pub const STALL: i32 = -32; // EPIPE: "I don't do that"
const UNLINKED: i32 = -104; // ECONNRESET: cancelled before it finished
const NO_ISO: u32 = 0xFFFF_FFFF;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Packet {
    pub offset: u32,
    pub length: u32,
    pub actual: u32,
}

/// One transfer Windows asks the device to make.
#[derive(Debug)]
pub struct Urb {
    pub seq: u32,
    pub ep: u32,
    pub input: bool, // towards the PC
    pub length: u32,
    pub start_frame: u32,
    pub setup: [u8; 8],
    /// What the PC sent (empty for input transfers).
    pub data: Vec<u8>,
    /// The timed slices of an audio transfer.
    pub packets: Vec<Packet>,
}

pub enum Command {
    Submit(Urb),
    Unlink { seq: u32, target: u32 },
}

fn read_words<const N: usize>(from: &mut impl Read) -> io::Result<[u32; N]> {
    let mut out = [0u32; N];
    for word in &mut out {
        let mut four = [0u8; 4];
        from.read_exact(&mut four)?;
        *word = u32::from_be_bytes(four);
    }
    Ok(out)
}

/// The next command after the device has been imported.
pub fn read_command(from: &mut impl Read) -> io::Result<Command> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    let [command, seq, _device, direction, ep] = read_words::<5>(from)?;
    let [a, length, start_frame, count, _interval] = read_words::<5>(from)?;
    let mut setup = [0u8; 8];
    from.read_exact(&mut setup)?;
    match command {
        1 => {
            let input = direction == 1;
            let count = if count == NO_ISO { 0 } else { count };
            if length > 1 << 20 || count > 1024 {
                return Err(bad("transfer too large"));
            }
            let mut data = vec![0u8; if input { 0 } else { length as usize }];
            from.read_exact(&mut data)?;
            let packets = (0..count)
                .map(|_| {
                    let [offset, length, _, _] = read_words::<4>(from)?;
                    Ok(Packet { offset, length, actual: 0 })
                })
                .collect::<io::Result<_>>()?;
            Ok(Command::Submit(Urb { seq, ep, input, length, start_frame, setup, data, packets }))
        }
        2 => Ok(Command::Unlink { seq, target: a }),
        _ => Err(bad("unknown command")),
    }
}

fn words(out: &mut Vec<u8>, values: &[u32]) {
    out.extend(values.iter().flat_map(|v| v.to_be_bytes()));
}

/// The reply that finishes `urb`. For audio, fill each packet's `actual` first;
/// `data` then holds the input packets back to back.
pub fn finished(urb: &Urb, status: i32, data: &[u8]) -> Vec<u8> {
    let data = if urb.input { &data[..data.len().min(urb.length as usize)] } else { &[] };
    let iso = !urb.packets.is_empty();
    let actual = if iso {
        urb.packets.iter().map(|p| p.actual).sum()
    } else if urb.input {
        data.len() as u32
    } else {
        urb.data.len() as u32
    };
    let count = if iso { urb.packets.len() as u32 } else { 0 };
    let mut out = Vec::with_capacity(48 + data.len() + urb.packets.len() * 16);
    words(&mut out, &[3, urb.seq, 0, 0, 0, status as u32, actual, urb.start_frame, count, 0, 0, 0]);
    out.extend_from_slice(data);
    for p in &urb.packets {
        words(&mut out, &[p.offset, p.length, p.actual, 0]);
    }
    out
}

/// The answer to a cancel: `was_pending` says whether it was caught in time.
pub fn unlinked(seq: u32, was_pending: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    words(&mut out, &[4, seq, 0, 0, 0, if was_pending { UNLINKED as u32 } else { 0 }, 0, 0, 0, 0, 0, 0]);
    out
}

fn device_record(out: &mut Vec<u8>) {
    let mut name = [0u8; 256 + 32];
    name[..25].copy_from_slice(b"/sys/devices/dualsensehub");
    name[256..256 + BUS_ID.len()].copy_from_slice(BUS_ID.as_bytes());
    out.extend_from_slice(&name);
    words(out, &[1, 1, 3]); // bus, device, high speed
    for at in [8, 10, 12] {
        out.extend(u16::from_le_bytes([DEVICE[at], DEVICE[at + 1]]).to_be_bytes());
    }
    // class, subclass, protocol, this configuration, configurations, interfaces
    out.extend([DEVICE[4], DEVICE[5], DEVICE[6], CONFIG[5], DEVICE[17], CONFIG[4]]);
}

/// Handle the opening request. True means the device was imported and
/// commands follow; false means this connection is done.
pub fn handshake(stream: &mut (impl Read + Write)) -> io::Result<bool> {
    let mut head = [0u8; 8];
    stream.read_exact(&mut head)?;
    let mut out = Vec::new();
    match u16::from_be_bytes([head[2], head[3]]) {
        // list the devices on offer
        0x8005 => {
            out.extend([0x01, 0x11, 0x00, 0x05]);
            words(&mut out, &[0, 1]);
            device_record(&mut out);
            for class in [[1, 1, 0, 0], [1, 2, 0, 0], [1, 2, 0, 0], [3, 0, 0, 0]] {
                out.extend(class);
            }
            stream.write_all(&out)?;
            Ok(false)
        }
        // take one of them
        0x8003 => {
            let mut id = [0u8; 32];
            stream.read_exact(&mut id)?;
            let ours = id.split(|&b| b == 0).next() == Some(BUS_ID.as_bytes());
            out.extend([0x01, 0x11, 0x00, 0x03]);
            words(&mut out, &[!ours as u32]);
            if ours {
                device_record(&mut out);
            }
            stream.write_all(&out)?;
            Ok(ours)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_are_well_formed() {
        assert_eq!(u16::from_le_bytes([CONFIG[2], CONFIG[3]]) as usize, CONFIG.len());
        let (mut at, mut interfaces, mut endpoints) = (0, 0, Vec::new());
        while at < CONFIG.len() {
            match CONFIG[at + 1] {
                4 if CONFIG[at + 3] == 0 => interfaces += 1,
                5 => endpoints.push(CONFIG[at + 2]),
                _ => {}
            }
            at += CONFIG[at] as usize;
        }
        assert_eq!(at, CONFIG.len());
        assert_eq!((interfaces, endpoints), (4, vec![0x01, 0x82, 0x84, 0x03]));
        let hid = &CONFIG[HID_AT..HID_AT + 9];
        assert_eq!(hid[..2], [9, 0x21]);
        assert_eq!(u16::from_le_bytes([hid[7], hid[8]]) as usize, REPORT.len());
    }

    #[test]
    fn an_audio_reply_lists_every_packet() {
        let urb = Urb {
            seq: 7, ep: 2, input: true, length: 384, start_frame: 5, setup: [0; 8], data: Vec::new(),
            packets: vec![Packet { offset: 0, length: 196, actual: 192 }, Packet { offset: 196, length: 196, actual: 192 }],
        };
        let reply = finished(&urb, 0, &[1u8; 384]);
        assert_eq!(reply.len(), 48 + 384 + 32);
        assert_eq!(u32::from_be_bytes(reply[24..28].try_into().unwrap()), 384);
        assert_eq!(u32::from_be_bytes(reply[32..36].try_into().unwrap()), 2);
    }
}
