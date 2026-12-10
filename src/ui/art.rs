//! The Clipin logo as pixels: a dark disc with a colored dot.
//!
//! Plain Rust with no dependencies, so the build script can include it too
//! (to embed the executable's icon) and the drawing stays in one place.

/// Dot color while recording.
pub const RECORDING_DOT: (u8, u8, u8) = (0xe5, 0x39, 0x35);
/// Dot color when something is wrong.
pub const ERROR_DOT: (u8, u8, u8) = (0x9e, 0x9e, 0x9e);

/// `size` x `size` pixels, top-down rows, as 0xAARRGGBB (straight alpha).
pub fn logo(size: u32, dot: (u8, u8, u8)) -> Vec<u32> {
    let center = (size as f32 - 1.0) / 2.0;
    let outer = size as f32 / 2.0;
    let inner = outer * 0.52;
    let mut pixels = Vec::with_capacity((size * size) as usize);
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let d = (dx * dx + dy * dy).sqrt();
            // Anti-aliased coverage of the outer disc and the inner dot.
            let disc = (outer - d).clamp(0.0, 1.0);
            let cover = (inner - d).clamp(0.0, 1.0);
            let mix = |base: u8, top: u8| -> u32 {
                (f32::from(base) * (1.0 - cover) + f32::from(top) * cover).round() as u32
            };
            let r = mix(0x20, dot.0);
            let g = mix(0x20, dot.1);
            let b = mix(0x24, dot.2);
            let a = (disc * 255.0).round() as u32;
            pixels.push((a << 24) | (r << 16) | (g << 8) | b);
        }
    }
    pixels
}
