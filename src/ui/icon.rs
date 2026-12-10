//! Tray and window icons drawn at runtime (no resource files needed).

use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS, CreateBitmap,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FW_NORMAL, GdiFlush,
    HBITMAP, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};
use windows::core::w;

use super::art;

#[derive(Clone, Copy)]
pub enum IconState {
    /// Recording normally: red dot.
    Recording,
    /// Something is wrong: gray dot.
    Error,
}

/// Creates a `size` x `size` icon: a dark disc with a colored dot. Returns
/// a null icon if GDI fails (the tray then shows a blank square).
pub fn create(size: i32, state: IconState) -> HICON {
    let size = size.clamp(16, 256);
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size,
        biHeight: -size, // top-down rows
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    let info = BITMAPINFO {
        bmiHeader: header,
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let Ok(color) = (unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) })
    else {
        return HICON::default();
    };

    let pixels =
        unsafe { std::slice::from_raw_parts_mut(bits as *mut u32, (size * size) as usize) };
    let dot = match state {
        IconState::Recording => art::RECORDING_DOT,
        IconState::Error => art::ERROR_DOT,
    };
    pixels.copy_from_slice(&art::logo(size as u32, dot));

    // All-zero AND mask: the alpha channel of the color bitmap decides.
    icon_from_bitmap(color, size)
}

/// Creates a `size` x `size` icon from a Segoe MDL2 Assets glyph drawn in
/// `color` (r, g, b). Returns a null icon if GDI fails.
pub fn glyph(size: i32, glyph: &str, color: (u8, u8, u8)) -> HICON {
    let size = size.clamp(8, 256);
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size,
        biHeight: -size,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    let info = BITMAPINFO {
        bmiHeader: header,
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let Ok(bitmap) = (unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) })
    else {
        return HICON::default();
    };

    // White glyph on black, anti-aliased in gray levels: the brightness of
    // each pixel becomes its alpha.
    unsafe {
        let dc = CreateCompatibleDC(None);
        let old_bitmap = SelectObject(dc, bitmap.into());
        let font = CreateFontW(
            -size,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe MDL2 Assets"),
        );
        let old_font = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00ff_ffff));
        let mut text: Vec<u16> = glyph.encode_utf16().collect();
        let mut area = RECT {
            left: 0,
            top: 0,
            right: size,
            bottom: size,
        };
        DrawTextW(
            dc,
            &mut text,
            &mut area,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        let _ = GdiFlush();
        SelectObject(dc, old_font);
        SelectObject(dc, old_bitmap);
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);
    }

    let pixels =
        unsafe { std::slice::from_raw_parts_mut(bits as *mut u32, (size * size) as usize) };
    let (r, g, b) = (u32::from(color.0), u32::from(color.1), u32::from(color.2));
    for pixel in pixels.iter_mut() {
        let coverage = (*pixel & 0xff)
            .max((*pixel >> 8) & 0xff)
            .max((*pixel >> 16) & 0xff);
        *pixel = (coverage << 24) | (r << 16) | (g << 8) | b;
    }
    icon_from_bitmap(bitmap, size)
}

/// Builds an icon from a 32-bit color bitmap with alpha, and deletes it.
fn icon_from_bitmap(color: HBITMAP, size: i32) -> HICON {
    let mask_bytes = vec![0u8; ((size + 15) / 16 * 2 * size) as usize];
    let mask = unsafe { CreateBitmap(size, size, 1, 1, Some(mask_bytes.as_ptr().cast())) };
    let icon_info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let icon = unsafe { CreateIconIndirect(&icon_info) }.unwrap_or_default();
    unsafe {
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
    }
    icon
}
