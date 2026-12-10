//! Process and top-level window discovery, used to follow an application
//! by executable name (window capture and per-application audio).

use std::collections::HashMap;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, HSTRING, PWSTR, w};

#[derive(Clone, Debug)]
pub struct ProcessInfo {
    pub pid: u32,
    pub parent: u32,
    /// Executable file name, e.g. "game.exe".
    pub exe: String,
}

/// Every running process (empty on failure).
pub fn list_processes() -> Vec<ProcessInfo> {
    let mut out = Vec::new();
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return out;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while ok {
        out.push(ProcessInfo {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            exe: wide_to_string(&entry.szExeFile),
        });
        ok = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snapshot) };
    out
}

/// The root processes running `exe`: instances whose parent is not the same
/// executable. Multi-process applications (browsers, Discord) have one root
/// and many children; capturing the root's process tree covers them all.
pub fn root_processes(exe: &str) -> Vec<u32> {
    let processes = list_processes();
    let names: HashMap<u32, &str> = processes.iter().map(|p| (p.pid, p.exe.as_str())).collect();
    processes
        .iter()
        .filter(|p| p.exe.eq_ignore_ascii_case(exe))
        .filter(|p| {
            names
                .get(&p.parent)
                .is_none_or(|parent| !parent.eq_ignore_ascii_case(exe))
        })
        .map(|p| p.pid)
        .collect()
}

/// Whether the process is still running.
pub fn is_running(pid: u32) -> bool {
    list_processes().iter().any(|p| p.pid == pid)
}

fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

/// The "File description" of an executable's version resource, which is
/// usually the product name ("Google Chrome" for chrome.exe).
pub fn file_description(path: &str) -> Option<String> {
    let wide = HSTRING::from(path);
    let size = unsafe { GetFileVersionInfoSizeW(&wide, None) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    unsafe { GetFileVersionInfoW(&wide, None, size, data.as_mut_ptr().cast()) }.ok()?;
    let mut ptr = std::ptr::null_mut();
    let mut len = 0u32;
    let has_translation = unsafe {
        VerQueryValueW(
            data.as_ptr().cast(),
            w!("\\VarFileInfo\\Translation"),
            &mut ptr,
            &mut len,
        )
    }
    .as_bool()
        && len >= 4
        && !ptr.is_null();
    let (language, codepage) = if has_translation {
        let pair = ptr as *const u16;
        unsafe { (pair.read_unaligned(), pair.add(1).read_unaligned()) }
    } else {
        (0x0409, 0x04b0)
    };
    let key = HSTRING::from(format!(
        "\\StringFileInfo\\{language:04x}{codepage:04x}\\FileDescription"
    ));
    let found = unsafe { VerQueryValueW(data.as_ptr().cast(), &key, &mut ptr, &mut len) };
    if !found.as_bool() || len == 0 || ptr.is_null() {
        return None;
    }
    // `ptr` points into `data`, which outlives this slice.
    let units = unsafe { std::slice::from_raw_parts(ptr as *const u16, len as usize) };
    let text = String::from_utf16_lossy(units);
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Full path of a process executable, if it can be queried.
pub fn image_path(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let name = image_name(handle);
    let _ = unsafe { CloseHandle(handle) };
    name
}

fn image_name(handle: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: HWND,
    pub exe: String,
    /// Full path of the executable.
    pub path: String,
    pub title: String,
    pub area: i64,
}

/// Visible, titled, unowned top-level windows (what the taskbar shows),
/// skipping this process.
pub fn list_windows() -> Vec<WindowInfo> {
    let mut found: Vec<(HWND, u32)> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(collect_window),
            LPARAM(&mut found as *mut Vec<(HWND, u32)> as isize),
        );
    }
    let own = std::process::id();
    let mut paths: HashMap<u32, Option<String>> = HashMap::new();
    let mut out = Vec::new();
    for (hwnd, pid) in found {
        if pid == own {
            continue;
        }
        let Some(path) = paths.entry(pid).or_insert_with(|| image_path(pid)).clone() else {
            continue;
        };
        let exe = file_name(&path);
        let mut rect = RECT::default();
        let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
        let area = i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top);
        out.push(WindowInfo {
            hwnd,
            exe,
            path,
            title: window_title(hwnd),
            area,
        });
    }
    out
}

/// The main window of the application running `exe` (the largest one).
pub fn find_window(exe: &str) -> Option<HWND> {
    list_windows()
        .into_iter()
        .filter(|w| w.exe.eq_ignore_ascii_case(exe) && w.area > 0)
        .max_by_key(|w| w.area)
        .map(|w| w.hwnd)
}

pub fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..copied.max(0) as usize])
}

unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let found = unsafe { &mut *(lparam.0 as *mut Vec<(HWND, u32)>) };
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool() && !is_cloaked(hwnd);
    let owned = unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|o| !o.is_invalid());
    let tool = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOOLWINDOW.0 != 0;
    if visible && !owned && !tool && unsafe { GetWindowTextLengthW(hwnd) } > 0 {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        found.push((hwnd, pid));
    }
    true.into()
}

/// Cloaked windows are "visible" but not shown (suspended UWP apps,
/// windows on other virtual desktops).
fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok()
        && cloaked != 0
}

fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}
