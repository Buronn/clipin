//! Small Win32 helpers shared by the tray and the settings window.

use std::path::Path;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateFontIndirectW, HFONT};
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowTextLengthW, GetWindowTextW, MB_ICONERROR, MB_ICONWARNING, MB_OK, MessageBoxW,
    NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS, SW_SHOWNORMAL, SendMessageW, SetWindowTextW,
    WM_SETFONT,
};
use windows::core::{HSTRING, PCWSTR, w};

/// Copies `text` into a fixed-size UTF-16 buffer, truncating and
/// null-terminating it.
pub fn copy_wide(buffer: &mut [u16], text: &str) {
    let mut len = 0;
    for (slot, unit) in buffer.iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
        len += 1;
    }
    let end = len.min(buffer.len().saturating_sub(1));
    buffer[end] = 0;
}

/// Scales a length in 96-DPI pixels to `dpi`.
pub fn scale(value: i32, dpi: u32) -> i32 {
    (value as i64 * dpi as i64 / 96) as i32
}

/// The system message font (what dialogs use) at `dpi`.
pub fn message_font(dpi: u32) -> HFONT {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some((&mut metrics as *mut NONCLIENTMETRICSW).cast()),
            0,
            dpi,
        )
    };
    if ok.is_err() {
        return HFONT::default();
    }
    unsafe { CreateFontIndirectW(&metrics.lfMessageFont) }
}

pub fn set_font(hwnd: HWND, font: HFONT) {
    unsafe {
        SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        )
    };
}

pub fn window_text(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; len as usize + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..copied.max(0) as usize])
}

pub fn set_window_text(hwnd: HWND, text: &str) {
    let _ = unsafe { SetWindowTextW(hwnd, &HSTRING::from(text)) };
}

pub fn error_box(owner: Option<HWND>, text: &str) {
    unsafe {
        MessageBoxW(
            owner,
            &HSTRING::from(text),
            w!("Clipium"),
            MB_OK | MB_ICONERROR,
        );
    }
}

pub fn warning_box(owner: Option<HWND>, text: &str) {
    unsafe {
        MessageBoxW(
            owner,
            &HSTRING::from(text),
            w!("Clipium"),
            MB_OK | MB_ICONWARNING,
        );
    }
}

/// Opens a folder in Explorer.
pub fn open_folder(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(path.as_os_str()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Opens Explorer with `file` selected.
pub fn reveal_file(file: &Path) {
    let args = format!("/select,\"{}\"", file.display());
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            w!("explorer.exe"),
            &HSTRING::from(args),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}
