//! Light and dark appearance.
//!
//! The painted parts of the settings window use a palette; the native
//! controls, the title bar and the menus are switched with the themes
//! Windows itself uses for dark mode (Windows 10 1903 and later).

use std::sync::OnceLock;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWINDOWATTRIBUTE, DwmSetWindowAttribute};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SendMessageW, WM_NCACTIVATE};
use windows::core::{BOOL, PCSTR, w};

/// Values of the `theme` setting, with their labels.
pub const THEMES: &[(&str, &str)] = &[
    ("system", "Same as Windows"),
    ("light", "Light"),
    ("dark", "Dark"),
];

/// Whether the `theme` setting resolves to dark right now.
pub fn is_dark(setting: &str) -> bool {
    match setting {
        "dark" => true,
        "light" => false,
        _ => system_prefers_dark(),
    }
}

/// The "Choose your default app mode" setting of Windows.
fn system_prefers_dark() -> bool {
    let mut value = 1u32;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    status.is_ok() && value == 0
}

fn build_number() -> u32 {
    static BUILD: OnceLock<u32> = OnceLock::new();
    *BUILD.get_or_init(|| {
        let mut buffer = [0u16; 32];
        let mut size = (buffer.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
                w!("CurrentBuildNumber"),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if !status.is_ok() {
            return 0;
        }
        let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..len])
            .trim()
            .parse()
            .unwrap_or(0)
    })
}

type RawProc = unsafe extern "system" fn() -> isize;

/// An undocumented uxtheme.dll export, by ordinal. These are what Windows
/// uses for its own dark mode; they exist from Windows 10 1903 (18362).
fn uxtheme(ordinal: u16) -> Option<RawProc> {
    if build_number() < 18362 {
        return None;
    }
    let module =
        unsafe { LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
    unsafe { GetProcAddress(module, PCSTR(ordinal as usize as *const u8)) }
}

/// Dark or light context menus and scroll bars for the whole process.
pub fn set_app_mode(dark: bool) {
    type SetPreferredAppMode = unsafe extern "system" fn(i32) -> i32;
    type FlushMenuThemes = unsafe extern "system" fn();
    if let Some(proc) = uxtheme(135) {
        // SAFETY: ordinal 135 is SetPreferredAppMode(PreferredAppMode)
        // from build 18362 on; 2 = force dark, 3 = force light.
        let set: SetPreferredAppMode = unsafe { std::mem::transmute::<RawProc, _>(proc) };
        unsafe { set(if dark { 2 } else { 3 }) };
    }
    if let Some(proc) = uxtheme(136) {
        // SAFETY: ordinal 136 is FlushMenuThemes(void).
        let flush: FlushMenuThemes = unsafe { std::mem::transmute::<RawProc, _>(proc) };
        unsafe { flush() };
    }
}

/// Lets a window (and its scroll bars) use the dark visual styles.
pub fn allow_dark(hwnd: HWND, dark: bool) {
    type AllowDarkModeForWindow = unsafe extern "system" fn(HWND, BOOL) -> BOOL;
    if let Some(proc) = uxtheme(133) {
        // SAFETY: ordinal 133 is AllowDarkModeForWindow(HWND, BOOL).
        let allow: AllowDarkModeForWindow = unsafe { std::mem::transmute::<RawProc, _>(proc) };
        let _ = unsafe { allow(hwnd, dark.into()) };
    }
}

/// Dark or light title bar.
pub fn title_bar(hwnd: HWND, dark: bool) {
    let value = BOOL::from(dark);
    let set = |attribute: i32| unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(attribute),
            &value as *const BOOL as *const _,
            size_of::<BOOL>() as u32,
        )
    };
    // DWMWA_USE_IMMERSIVE_DARK_MODE is 20 from build 18985, 19 before.
    if set(20).is_err() {
        let _ = set(19);
    }
    // Windows 10 repaints the caption only when the activation changes.
    if unsafe { GetForegroundWindow() } == hwnd {
        unsafe {
            SendMessageW(hwnd, WM_NCACTIVATE, Some(WPARAM(0)), Some(LPARAM(0)));
            SendMessageW(hwnd, WM_NCACTIVATE, Some(WPARAM(1)), Some(LPARAM(0)));
        }
    }
}
