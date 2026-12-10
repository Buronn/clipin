//! Embeds the application manifest (visual styles, per-monitor DPI
//! awareness), the icon and the version information.
//!
//! The icon and version resources are written as a compiled resource file
//! (.res) by hand, so no resource compiler is needed: the MSVC linker takes
//! the .res file directly.

#[path = "src/ui/art.rs"]
#[allow(dead_code)]
mod art;

use std::path::{Path, PathBuf};

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const LANG_EN_US: u16 = 0x0409;
/// Sizes of the embedded icon images (Explorer scales the largest up).
const ICON_SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 128];

fn main() {
    println!("cargo:rerun-if-changed=clipin.manifest");
    println!("cargo:rerun-if-changed=src/ui/art.rs");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let manifest = root.join("clipin.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
        manifest.display()
    );

    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_else(|_| ".".into()));
    let res = out.join("clipin.res");
    match write_resources(&res) {
        Ok(()) => println!("cargo:rustc-link-arg-bins={}", res.display()),
        Err(e) => println!("cargo:warning=cannot write the icon resources: {e}"),
    }
}

fn write_resources(path: &Path) -> std::io::Result<()> {
    let mut res = Vec::new();
    // A .res file starts with an empty entry.
    resource(&mut res, 0, 0, 0, 0, &[]);

    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes()); // reserved
    group.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    group.extend_from_slice(&(ICON_SIZES.len() as u16).to_le_bytes());
    for (index, &size) in ICON_SIZES.iter().enumerate() {
        let id = index as u16 + 1;
        let image = icon_image(size);
        group.push(if size >= 256 { 0 } else { size as u8 });
        group.push(if size >= 256 { 0 } else { size as u8 });
        group.push(0); // colors
        group.push(0); // reserved
        group.extend_from_slice(&1u16.to_le_bytes()); // planes
        group.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        group.extend_from_slice(&(image.len() as u32).to_le_bytes());
        group.extend_from_slice(&id.to_le_bytes());
        resource(&mut res, RT_ICON, id, 0x1010, LANG_EN_US, &image);
    }
    resource(&mut res, RT_GROUP_ICON, 1, 0x1030, LANG_EN_US, &group);
    resource(&mut res, RT_VERSION, 1, 0x0030, LANG_EN_US, &version_info());
    std::fs::write(path, res)
}

/// Appends one resource with an ordinal type and name.
fn resource(out: &mut Vec<u8>, kind: u16, name: u16, flags: u16, language: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes()); // header size
    out.extend_from_slice(&0xffffu16.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&0xffffu16.to_le_bytes());
    out.extend_from_slice(&name.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // data version
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&language.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // version
    out.extend_from_slice(&0u32.to_le_bytes()); // characteristics
    out.extend_from_slice(data);
    pad4(out);
}

/// One icon image: a 32-bit DIB (bottom-up, double height) plus an empty
/// AND mask; the alpha channel decides transparency.
fn icon_image(size: u32) -> Vec<u8> {
    let pixels = art::logo(size, art::RECORDING_DOT);
    let mask_row = size.div_ceil(32) * 4;
    let image_bytes = size * size * 4 + mask_row * size;
    let mut out = Vec::with_capacity(40 + image_bytes as usize);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&(2 * size as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&image_bytes.to_le_bytes());
    out.extend_from_slice(&[0u8; 16]); // resolution and palette fields
    for row in (0..size).rev() {
        for x in 0..size {
            let argb = pixels[(row * size + x) as usize];
            out.extend_from_slice(&argb.to_le_bytes()); // B, G, R, A
        }
    }
    out.resize(out.len() + (mask_row * size) as usize, 0);
    out
}

enum Value {
    None,
    Text(String),
    Binary(Vec<u8>),
}

/// A node of the VS_VERSIONINFO tree.
fn node(key: &str, value: Value, children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0u8; 6];
    for unit in key.encode_utf16().chain(std::iter::once(0)) {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    pad4(&mut out);
    let (value_length, kind) = match value {
        Value::None => (0u16, 1u16),
        Value::Text(text) => {
            let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            for unit in &units {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            (units.len() as u16, 1)
        }
        Value::Binary(data) => {
            out.extend_from_slice(&data);
            (data.len() as u16, 0)
        }
    };
    for child in children {
        pad4(&mut out);
        out.extend_from_slice(child);
    }
    let length = out.len() as u16;
    out[0..2].copy_from_slice(&length.to_le_bytes());
    out[2..4].copy_from_slice(&value_length.to_le_bytes());
    out[4..6].copy_from_slice(&kind.to_le_bytes());
    out
}

fn version_info() -> Vec<u8> {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|p| p.parse::<u32>().unwrap_or(0));
    let (major, minor, patch) = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    let ms = (major << 16) | (minor & 0xffff);
    let ls = patch << 16;

    let mut fixed = Vec::new();
    for value in [
        0xfeef_04bd, // signature
        0x0001_0000, // structure version
        ms,          // file version
        ls,
        ms, // product version
        ls,
        0x3f,        // flags mask
        0,           // flags
        0x0004_0004, // VOS_NT_WINDOWS32
        1,           // VFT_APP
        0,           // subtype
        0,           // date
        0,
    ] {
        fixed.extend_from_slice(&u32::to_le_bytes(value));
    }

    let text = |key: &str, value: &str| node(key, Value::Text(value.to_string()), &[]);
    let strings = [
        text("CompanyName", "Clipin"),
        text("FileDescription", "Clipin"),
        text("FileVersion", &version),
        text("InternalName", "clipin"),
        text("LegalCopyright", "MIT License"),
        text("OriginalFilename", "clipin.exe"),
        text("ProductName", "Clipin"),
        text("ProductVersion", &version),
    ];
    let table = node("040904b0", Value::None, &strings);
    let string_info = node("StringFileInfo", Value::None, &[table]);
    let mut translation = Vec::new();
    translation.extend_from_slice(&LANG_EN_US.to_le_bytes());
    translation.extend_from_slice(&1200u16.to_le_bytes()); // Unicode
    let var = node("Translation", Value::Binary(translation), &[]);
    let var_info = node("VarFileInfo", Value::None, &[var]);
    node(
        "VS_VERSION_INFO",
        Value::Binary(fixed),
        &[string_info, var_info],
    )
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
