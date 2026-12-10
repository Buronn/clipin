//! Notification area (system tray) icon.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetSystemMetrics, HICON, SM_CXSMICON};

use super::icon::{self, IconState};
use super::util::copy_wide;

const TRAY_ID: u32 = 1;

pub struct Tray {
    hwnd: HWND,
    callback_message: u32,
    recording_icon: HICON,
    error_icon: HICON,
    state: IconState,
    tooltip: String,
}

impl Tray {
    pub fn new(hwnd: HWND, callback_message: u32) -> Self {
        // Small icon size already accounts for the system DPI.
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
        Self {
            hwnd,
            callback_message,
            recording_icon: icon::create(size, IconState::Recording),
            error_icon: icon::create(size, IconState::Error),
            state: IconState::Recording,
            tooltip: "Clipium".into(),
        }
    }

    fn data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: self.callback_message,
            hIcon: match self.state {
                IconState::Recording => self.recording_icon,
                IconState::Error => self.error_icon,
            },
            ..Default::default()
        };
        copy_wide(&mut data.szTip, &self.tooltip);
        data
    }

    /// Adds the icon (also used after Explorer restarts).
    pub fn add(&self) -> bool {
        let mut data = self.data();
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) };
        added
    }

    pub fn update(&mut self, tooltip: &str, state: IconState) {
        self.tooltip = tooltip.to_string();
        self.state = state;
        let data = self.data();
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// Shows a notification (a toast on Windows 10/11).
    pub fn notify(&self, title: &str, text: &str, error: bool) {
        let mut data = self.data();
        data.uFlags |= NIF_INFO;
        data.dwInfoFlags = if error { NIIF_ERROR } else { NIIF_INFO };
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    pub fn remove(&self) {
        let data = self.data();
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
        unsafe {
            let _ = DestroyIcon(self.recording_icon);
            let _ = DestroyIcon(self.error_icon);
        }
    }
}
