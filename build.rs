//! Puts the icon into the program file, so shortcuts and the installer show it.
//! Writes a Windows .res file by hand; no resource compiler needed.

mod icon {
    include!("src/icon.rs");
}

const ICON: u16 = 3;
const GROUP_ICON: u16 = 14;

fn entry(res: &mut Vec<u8>, kind: u16, name: u16, data: &[u8]) {
    res.extend((data.len() as u32).to_le_bytes());
    res.extend(32u32.to_le_bytes()); // header size
    for id in [0xFFFF, kind, 0xFFFF, name] {
        res.extend(u16::to_le_bytes(id));
    }
    res.extend(0u32.to_le_bytes()); // data version
    res.extend(0x1030u16.to_le_bytes()); // memory flags
    res.extend(0x0409u16.to_le_bytes()); // English
    res.extend([0; 8]);
    res.extend(data);
    while res.len() % 4 != 0 {
        res.push(0);
    }
}

fn image(size: i32) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend(40u32.to_le_bytes());
    data.extend(size.to_le_bytes());
    data.extend((size * 2).to_le_bytes()); // colour rows plus mask rows
    data.extend(1u16.to_le_bytes());
    data.extend(32u16.to_le_bytes());
    data.extend([0; 24]);
    let pixels = icon::pixels(size);
    for row in pixels.chunks(size as usize).rev() {
        for pixel in row {
            data.extend(pixel.to_le_bytes());
        }
    }
    let mask_row = (size as usize).div_ceil(32) * 4;
    data.extend(vec![0; mask_row * size as usize]); // the alpha channel does the work
    data
}

fn main() {
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let sizes = [16, 24, 32, 48, 64, 256];
    let mut res = Vec::new();
    res.extend(0u32.to_le_bytes()); // the empty first entry every .res starts with
    res.extend(32u32.to_le_bytes());
    res.extend([0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0]);
    res.extend([0; 16]);
    let mut group = Vec::new();
    group.extend([0, 0, 1, 0]);
    group.extend((sizes.len() as u16).to_le_bytes());
    for (i, size) in sizes.into_iter().enumerate() {
        let data = image(size);
        let id = i as u16 + 1;
        entry(&mut res, ICON, id, &data);
        group.extend([size as u8, size as u8, 0, 0]); // 256 is written as 0
        group.extend(1u16.to_le_bytes());
        group.extend(32u16.to_le_bytes());
        group.extend((data.len() as u32).to_le_bytes());
        group.extend(id.to_le_bytes());
    }
    entry(&mut res, GROUP_ICON, 1, &group);
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("icon.res");
    std::fs::write(&out, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
