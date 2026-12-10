//! Settings window built from standard Win32 controls.
//!
//! The window is modeless and lives on the UI thread. Like the main window,
//! its state sits in a thread-local `RefCell`, and anything modal (message
//! boxes, the folder picker, DestroyWindow) runs only after the state borrow
//! has been released.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_BTNFACE, DeleteObject, HBRUSH, HFONT};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    HKM_GETHOTKEY, HKM_SETHOTKEY, HOTKEY_CLASSW, HOTKEYF_ALT, HOTKEYF_CONTROL, HOTKEYF_SHIFT,
    LIST_VIEW_ITEM_STATE_FLAGS, LVCF_WIDTH, LVCOLUMNW, LVIF_TEXT, LVIS_FOCUSED, LVIS_SELECTED,
    LVIS_STATEIMAGEMASK, LVITEMW, LVM_GETITEMSTATE, LVM_INSERTCOLUMNW, LVM_INSERTITEMW,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMSTATE, LVN_ITEMCHANGED, LVS_EX_CHECKBOXES,
    LVS_EX_FULLROWSELECT, LVS_NOCOLUMNHEADER, LVS_REPORT, LVS_SHOWSELALWAYS, LVS_SINGLESEL, NMHDR,
    NMLISTVIEW, TBM_SETPOS, TBM_SETRANGEMAX, TBM_SETRANGEMIN, TBS_HORZ, TBS_NOTICKS,
    TRACKBAR_CLASSW, UDM_SETPOS32, UDM_SETRANGE32, UDS_ALIGNRIGHT, UDS_ARROWKEYS, UDS_AUTOBUDDY,
    UDS_NOTHOUSANDS, UDS_SETBUDDYINT, UPDOWN_CLASSW, WC_BUTTONW, WC_COMBOBOXW, WC_EDITW,
    WC_LISTVIEWW, WC_STATICW,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX, CB_ADDSTRING,
    CB_GETCURSEL, CB_SETCURSEL, CBS_DROPDOWNLIST, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyWindow, ES_AUTOHSCROLL, ES_NUMBER, GetSystemMetrics, HICON, HMENU, ICON_BIG, ICON_SMALL,
    IDCANCEL, IDOK, IsDialogMessageW, IsWindow, MSG, PostMessageW, RegisterClassExW, SM_CXICON,
    SM_CXSCREEN, SM_CXSMICON, SM_CYSCREEN, SW_SHOW, SendMessageW, SetForegroundWindow, ShowWindow,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_HSCROLL, WM_NOTIFY,
    WM_SETICON, WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_CONTROLPARENT,
    WS_EX_DLGMODALFRAME, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    WS_VSCROLL,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use super::WM_APP_SETTINGS_DONE;
use super::icon::{self, IconState};
use super::util::{self, scale};
use crate::audio::devices;
use crate::config::{self, Config, MicrophoneConfig};
use crate::d3d;
use crate::hotkey::{self, Hotkey};

const CLASS_NAME: PCWSTR = w!("ClipiumSettings");
const TBM_GETPOS: u32 = 0x0400;

const ID_BROWSE: i32 = 100;
const ID_SOURCES: i32 = 101;
const ID_VOLUME: i32 = 102;

const RESOLUTIONS: &[(u32, &str)] = &[
    (0, "Native (no scaling)"),
    (2160, "2160p (4K)"),
    (1440, "1440p"),
    (1080, "1080p"),
    (900, "900p"),
    (720, "720p"),
    (480, "480p"),
];
const FRAME_RATES: &[u32] = &[30, 60, 120, 144];
const CAPTURE_METHODS: &[(&str, &str)] = &[
    ("dxgi", "Desktop Duplication (no border)"),
    ("wgc", "Windows Graphics Capture"),
];

/// What the main window passes when opening the settings.
pub struct Input {
    pub config: Config,
    pub owner: HWND,
}

enum RowKind {
    System,
    DefaultMicrophone,
    Microphone(String),
}

struct SourceRow {
    kind: RowKind,
    name: String,
    volume: u32,
}

struct Controls {
    buffer: HWND,
    hotkey: HWND,
    output: HWND,
    monitor: HWND,
    method: HWND,
    resolution: HWND,
    fps: HWND,
    bitrate: HWND,
    cursor: HWND,
    sources: HWND,
    volume: HWND,
    volume_label: HWND,
    separate: HWND,
    audio_bitrate: HWND,
    autostart: HWND,
}

struct Settings {
    hwnd: HWND,
    owner: HWND,
    font: HFONT,
    icons: [HICON; 2],
    base: Config,
    monitors: Vec<String>,
    resolutions: Vec<u32>,
    frame_rates: Vec<u32>,
    rows: Vec<SourceRow>,
    selected: Option<usize>,
    saved: bool,
    c: Controls,
}

thread_local! {
    static STATE: RefCell<Option<Settings>> = const { RefCell::new(None) };
    static RESULT: RefCell<Option<Config>> = const { RefCell::new(None) };
    static OPEN_HWND: Cell<isize> = const { Cell::new(0) };
}

fn with_state<R>(f: impl FnOnce(&mut Settings) -> R) -> Option<R> {
    STATE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(f),
        Err(_) => None,
    })
}

pub fn register_class(instance: HINSTANCE) -> Result<()> {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(settings_proc),
        hInstance: instance,
        lpszClassName: CLASS_NAME,
        hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as isize as _),
        hCursor: unsafe {
            windows::Win32::UI::WindowsAndMessaging::LoadCursorW(
                None,
                windows::Win32::UI::WindowsAndMessaging::IDC_ARROW,
            )
        }
        .unwrap_or_default(),
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&class) } == 0 {
        bail!("cannot register the settings window class");
    }
    Ok(())
}

/// Lets the settings window handle Tab, Enter and Escape.
pub fn is_dialog_message(msg: &MSG) -> bool {
    let raw = OPEN_HWND.with(Cell::get);
    if raw == 0 {
        return false;
    }
    unsafe { IsDialogMessageW(HWND(raw as _), msg) }.as_bool()
}

/// The configuration produced by the last "Save".
pub fn take_result() -> Option<Config> {
    RESULT.with(|cell| cell.borrow_mut().take())
}

/// Closes the window without saving (used on exit).
pub fn close() {
    let raw = OPEN_HWND.with(Cell::get);
    if raw != 0 {
        let _ = unsafe { DestroyWindow(HWND(raw as _)) };
    }
}

pub fn open(input: Input) -> Result<()> {
    let raw = OPEN_HWND.with(Cell::get);
    if raw != 0 && unsafe { IsWindow(Some(HWND(raw as _))) }.as_bool() {
        let _ = unsafe { SetForegroundWindow(HWND(raw as _)) };
        return Ok(());
    }

    let dpi = unsafe { GetDpiForSystem() };
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let ex_style = WS_EX_CONTROLPARENT | WS_EX_DLGMODALFRAME;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: scale(CLIENT_W, dpi),
        bottom: scale(CLIENT_H, dpi),
    };
    let _ = unsafe { AdjustWindowRectExForDpi(&mut rect, style, false, ex_style, dpi) };
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    let x = (unsafe { GetSystemMetrics(SM_CXSCREEN) } - width) / 2;
    let y = (unsafe { GetSystemMetrics(SM_CYSCREEN) } - height) / 2;

    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            CLASS_NAME,
            w!("Clipium Settings"),
            style,
            x.max(0),
            y.max(0),
            width,
            height,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .context("cannot create the settings window")?;

    let built = build(hwnd, instance, dpi, input);
    let state = match built {
        Ok(state) => state,
        Err(e) => {
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(e);
        }
    };
    STATE.with(|cell| *cell.borrow_mut() = Some(state));
    OPEN_HWND.with(|cell| cell.set(hwnd.0 as isize));

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

// Layout in 96-DPI pixels.
const CLIENT_W: i32 = 470;
const CLIENT_H: i32 = 648;
const MARGIN: i32 = 12;
const LABEL_X: i32 = 26;
const LABEL_W: i32 = 150;
const FIELD_X: i32 = 182;
const FIELD_W: i32 = 262;
const ROW: i32 = 30;
const FIELD_H: i32 = 23;

struct Builder {
    parent: HWND,
    instance: HINSTANCE,
    font: HFONT,
    dpi: u32,
}

impl Builder {
    #[allow(clippy::too_many_arguments)]
    fn make(
        &self,
        class: PCWSTR,
        text: &str,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
    ) -> Result<HWND> {
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                &HSTRING::from(text),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                scale(x, self.dpi),
                scale(y, self.dpi),
                scale(w, self.dpi),
                scale(h, self.dpi),
                Some(self.parent),
                Some(HMENU(id as isize as _)),
                Some(self.instance),
                None,
            )
        }
        .with_context(|| format!("cannot create control '{text}'"))?;
        util::set_font(hwnd, self.font);
        Ok(hwnd)
    }

    fn label(&self, text: &str, y: i32) -> Result<HWND> {
        self.make(WC_STATICW, text, 0, LABEL_X, y + 4, LABEL_W, 18, 0)
    }

    fn group(&self, text: &str, y: i32, h: i32) -> Result<HWND> {
        self.make(
            WC_BUTTONW,
            text,
            BS_GROUPBOX as u32,
            MARGIN,
            y,
            CLIENT_W - 2 * MARGIN,
            h,
            0,
        )
    }

    fn combo(&self, y: i32, w: i32, items: &[String], selected: usize) -> Result<HWND> {
        let combo = self.make(
            WC_COMBOBOXW,
            "",
            CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | WS_TABSTOP.0,
            FIELD_X,
            y,
            w,
            240,
            0,
        )?;
        for item in items {
            let text = HSTRING::from(item.as_str());
            send(combo, CB_ADDSTRING, 0, text.as_ptr() as isize);
        }
        send(combo, CB_SETCURSEL, selected, 0);
        Ok(combo)
    }

    fn number(&self, y: i32, value: u32, min: i32, max: i32) -> Result<HWND> {
        let edit = self.make(
            WC_EDITW,
            &value.to_string(),
            ES_NUMBER as u32 | ES_AUTOHSCROLL as u32 | WS_BORDER.0 | WS_TABSTOP.0,
            FIELD_X,
            y,
            80,
            FIELD_H,
            0,
        )?;
        let updown = self.make(
            UPDOWN_CLASSW,
            "",
            UDS_AUTOBUDDY | UDS_SETBUDDYINT | UDS_ALIGNRIGHT | UDS_ARROWKEYS | UDS_NOTHOUSANDS,
            0,
            0,
            0,
            0,
            0,
        )?;
        send(updown, UDM_SETRANGE32, min as usize, max as isize);
        // Buddying resets the edit text to the up-down position, so set it.
        send(updown, UDM_SETPOS32, 0, value as isize);
        Ok(edit)
    }

    fn checkbox(&self, text: &str, x: i32, y: i32, w: i32, checked: bool) -> Result<HWND> {
        let check = self.make(
            WC_BUTTONW,
            text,
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0,
            x,
            y,
            w,
            FIELD_H,
            0,
        )?;
        send(check, BM_SETCHECK, usize::from(checked), 0);
        Ok(check)
    }
}

fn send(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wparam)), Some(LPARAM(lparam))) }.0
}

fn build(hwnd: HWND, instance: HINSTANCE, dpi: u32, input: Input) -> Result<Settings> {
    let config = input.config;
    let font = util::message_font(dpi);
    let b = Builder {
        parent: hwnd,
        instance,
        font,
        dpi,
    };

    let icons = [
        icon::create(
            unsafe { GetSystemMetrics(SM_CXSMICON) },
            IconState::Recording,
        ),
        icon::create(unsafe { GetSystemMetrics(SM_CXICON) }, IconState::Recording),
    ];
    send(hwnd, WM_SETICON, ICON_SMALL as usize, icons[0].0 as isize);
    send(hwnd, WM_SETICON, ICON_BIG as usize, icons[1].0 as isize);

    // Recording ---------------------------------------------------------
    let mut y = 8;
    b.group("Recording", y, 20 + 3 * ROW + 6)?;
    y += 22;
    b.label("Replay length (seconds)", y)?;
    let buffer = b.number(
        y,
        config.buffer_seconds,
        config::MIN_BUFFER_SECS as i32,
        config::MAX_BUFFER_SECS as i32,
    )?;
    y += ROW;
    b.label("Save clip hotkey", y)?;
    let hotkey = b.make(
        HOTKEY_CLASSW,
        "",
        WS_BORDER.0 | WS_TABSTOP.0,
        FIELD_X,
        y,
        170,
        FIELD_H,
        0,
    )?;
    let key = config.hotkey();
    send(
        hotkey,
        HKM_SETHOTKEY,
        (key.vk as usize) | (to_hotkeyf(key.modifiers) << 8),
        0,
    );
    y += ROW;
    b.label("Clips folder", y)?;
    let output = b.make(
        WC_EDITW,
        &config.output_dir.display().to_string(),
        ES_AUTOHSCROLL as u32 | WS_BORDER.0 | WS_TABSTOP.0,
        FIELD_X,
        y,
        FIELD_W - 82,
        FIELD_H,
        0,
    )?;
    b.make(
        WC_BUTTONW,
        "Browse...",
        WS_TABSTOP.0,
        FIELD_X + FIELD_W - 76,
        y - 1,
        76,
        FIELD_H + 2,
        ID_BROWSE,
    )?;
    y += ROW + 12;

    // Video -------------------------------------------------------------
    b.group("Video", y, 20 + 6 * ROW + 6)?;
    y += 22;
    let monitor_list = d3d::list_monitors().unwrap_or_default();
    let mut monitors = vec![String::new()];
    let mut monitor_labels = vec!["Primary monitor".to_string()];
    for m in &monitor_list {
        monitors.push(m.output_name.clone());
        monitor_labels.push(m.label());
    }
    let monitor_index = monitors
        .iter()
        .position(|name| !name.is_empty() && name.eq_ignore_ascii_case(&config.video.monitor))
        .unwrap_or(0);
    b.label("Monitor", y)?;
    let monitor = b.combo(y, FIELD_W, &monitor_labels, monitor_index)?;
    y += ROW;

    b.label("Capture method", y)?;
    let method_labels: Vec<String> = CAPTURE_METHODS.iter().map(|(_, l)| l.to_string()).collect();
    let method_index = CAPTURE_METHODS
        .iter()
        .position(|(id, _)| *id == config.video.capture_method)
        .unwrap_or(0);
    let method = b.combo(y, FIELD_W, &method_labels, method_index)?;
    y += ROW;

    b.label("Resolution", y)?;
    let mut resolutions: Vec<u32> = RESOLUTIONS.iter().map(|(h, _)| *h).collect();
    let mut resolution_labels: Vec<String> =
        RESOLUTIONS.iter().map(|(_, l)| l.to_string()).collect();
    if !resolutions.contains(&config.video.max_height) {
        resolutions.push(config.video.max_height);
        resolution_labels.push(format!("{}p", config.video.max_height));
    }
    let resolution_index = resolutions
        .iter()
        .position(|&h| h == config.video.max_height)
        .unwrap_or(0);
    let resolution = b.combo(y, 170, &resolution_labels, resolution_index)?;
    y += ROW;

    b.label("Frame rate", y)?;
    let mut frame_rates = FRAME_RATES.to_vec();
    if !frame_rates.contains(&config.video.fps) {
        frame_rates.push(config.video.fps);
    }
    let fps_labels: Vec<String> = frame_rates.iter().map(|f| format!("{f} fps")).collect();
    let fps_index = frame_rates
        .iter()
        .position(|&f| f == config.video.fps)
        .unwrap_or(1);
    let fps = b.combo(y, 170, &fps_labels, fps_index)?;
    y += ROW;

    b.label("Video bitrate (Mbps)", y)?;
    let bitrate = b.number(y, config.video.bitrate_mbps, 1, 150)?;
    y += ROW;
    let cursor = b.checkbox(
        "Capture the mouse cursor",
        LABEL_X,
        y,
        300,
        config.video.capture_cursor,
    )?;
    y += ROW + 12;

    // Audio -------------------------------------------------------------
    const LIST_H: i32 = 96;
    b.group("Audio", y, 20 + LIST_H + 8 + 3 * ROW + 6)?;
    y += 22;
    let sources = b.make(
        WC_LISTVIEWW,
        "",
        LVS_REPORT
            | LVS_NOCOLUMNHEADER
            | LVS_SINGLESEL
            | LVS_SHOWSELALWAYS
            | WS_BORDER.0
            | WS_TABSTOP.0,
        LABEL_X,
        y,
        CLIENT_W - 2 * LABEL_X,
        LIST_H,
        ID_SOURCES,
    )?;
    let ex = (LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT) as isize;
    send(sources, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex);
    let column = LVCOLUMNW {
        mask: LVCF_WIDTH,
        cx: scale(CLIENT_W - 2 * LABEL_X - 24, dpi),
        ..Default::default()
    };
    send(sources, LVM_INSERTCOLUMNW, 0, &column as *const _ as isize);

    let rows = source_rows(&config);
    for (index, row) in rows.iter().enumerate() {
        let mut text: Vec<u16> = row.name.encode_utf16().chain(std::iter::once(0)).collect();
        let item = LVITEMW {
            mask: LVIF_TEXT,
            iItem: index as i32,
            pszText: PWSTR(text.as_mut_ptr()),
            ..Default::default()
        };
        send(sources, LVM_INSERTITEMW, 0, &item as *const _ as isize);
        let checked = match &row.kind {
            RowKind::System => config.audio.system_audio,
            RowKind::DefaultMicrophone => config.audio.microphones.iter().any(|m| m.id.is_empty()),
            RowKind::Microphone(id) => config.audio.microphones.iter().any(|m| &m.id == id),
        };
        set_item_state(
            sources,
            index,
            if checked { 2 << 12 } else { 1 << 12 },
            LVIS_STATEIMAGEMASK.0,
        );
    }
    y += LIST_H + 8;

    b.label("Volume of selected", y)?;
    let volume = b.make(
        TRACKBAR_CLASSW,
        "",
        TBS_HORZ | TBS_NOTICKS | WS_TABSTOP.0,
        FIELD_X - 6,
        y,
        200,
        FIELD_H + 4,
        ID_VOLUME,
    )?;
    send(volume, TBM_SETRANGEMIN, 0, 0);
    send(volume, TBM_SETRANGEMAX, 1, 200);
    let volume_label = b.make(WC_STATICW, "", 0, FIELD_X + 200, y + 4, 60, 18, 0)?;
    y += ROW;
    let separate = b.checkbox(
        "Save each source in its own track (for editing)",
        LABEL_X,
        y,
        CLIENT_W - 2 * LABEL_X,
        config.audio.separate_tracks,
    )?;
    y += ROW;
    b.label("Audio bitrate", y)?;
    let bitrate_labels: Vec<String> = crate::audio::aac::SUPPORTED_BITRATES
        .iter()
        .map(|b| format!("{} kbps", b / 1000))
        .collect();
    let bitrate_index = crate::audio::aac::SUPPORTED_BITRATES
        .iter()
        .position(|&b| b == config.audio.bitrate_kbps * 1000)
        .unwrap_or(2);
    let audio_bitrate = b.combo(y, 170, &bitrate_labels, bitrate_index)?;
    y += ROW + 14;

    // Footer ------------------------------------------------------------
    b.make(
        WC_STATICW,
        "Changing video or audio settings restarts recording (the buffer is cleared).",
        0,
        MARGIN,
        y,
        CLIENT_W - 2 * MARGIN,
        18,
        0,
    )?;
    y += 26;
    let autostart = b.checkbox(
        "Start with Windows",
        MARGIN,
        y,
        200,
        config.start_with_windows,
    )?;
    b.make(
        WC_BUTTONW,
        "Save",
        BS_DEFPUSHBUTTON as u32 | WS_TABSTOP.0,
        CLIENT_W - MARGIN - 2 * 84 - 8,
        y - 2,
        84,
        26,
        IDOK.0,
    )?;
    b.make(
        WC_BUTTONW,
        "Cancel",
        WS_TABSTOP.0,
        CLIENT_W - MARGIN - 84,
        y - 2,
        84,
        26,
        IDCANCEL.0,
    )?;

    let mut state = Settings {
        hwnd,
        owner: input.owner,
        font,
        icons,
        base: config,
        monitors,
        resolutions,
        frame_rates,
        rows,
        selected: None,
        saved: false,
        c: Controls {
            buffer,
            hotkey,
            output,
            monitor,
            method,
            resolution,
            fps,
            bitrate,
            cursor,
            sources,
            volume,
            volume_label,
            separate,
            audio_bitrate,
            autostart,
        },
    };
    if !state.rows.is_empty() {
        set_item_state(
            state.c.sources,
            0,
            LVIS_SELECTED.0 | LVIS_FOCUSED.0,
            LVIS_SELECTED.0 | LVIS_FOCUSED.0,
        );
        state.select_row(Some(0));
    } else {
        state.select_row(None);
    }
    Ok(state)
}

/// Rows of the audio source list: system audio, default microphone, every
/// connected microphone, plus configured ones that are not connected now.
fn source_rows(config: &Config) -> Vec<SourceRow> {
    let mut rows = vec![SourceRow {
        kind: RowKind::System,
        name: "System audio (what you hear)".into(),
        volume: config.audio.system_volume,
    }];
    let volume_of = |id: &str| {
        config
            .audio
            .microphones
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.volume)
            .unwrap_or(100)
    };
    rows.push(SourceRow {
        kind: RowKind::DefaultMicrophone,
        name: "Default microphone".into(),
        volume: volume_of(""),
    });
    let connected = devices::list_microphones().unwrap_or_default();
    for device in &connected {
        rows.push(SourceRow {
            kind: RowKind::Microphone(device.id.clone()),
            name: device.name.clone(),
            volume: volume_of(&device.id),
        });
    }
    for mic in &config.audio.microphones {
        if !mic.id.is_empty() && !connected.iter().any(|d| d.id == mic.id) {
            rows.push(SourceRow {
                kind: RowKind::Microphone(mic.id.clone()),
                name: format!("{} (disconnected)", mic.name),
                volume: mic.volume,
            });
        }
    }
    rows
}

fn set_item_state(list: HWND, index: usize, state: u32, mask: u32) {
    let item = LVITEMW {
        stateMask: LIST_VIEW_ITEM_STATE_FLAGS(mask),
        state: LIST_VIEW_ITEM_STATE_FLAGS(state),
        ..Default::default()
    };
    send(list, LVM_SETITEMSTATE, index, &item as *const _ as isize);
}

fn is_checked(list: HWND, index: usize) -> bool {
    let state = send(
        list,
        LVM_GETITEMSTATE,
        index,
        LVIS_STATEIMAGEMASK.0 as isize,
    ) as u32;
    (state >> 12) == 2
}

fn to_hotkeyf(modifiers: u32) -> usize {
    let mut flags = 0;
    if modifiers & hotkey::MOD_ALT != 0 {
        flags |= HOTKEYF_ALT;
    }
    if modifiers & hotkey::MOD_CONTROL != 0 {
        flags |= HOTKEYF_CONTROL;
    }
    if modifiers & hotkey::MOD_SHIFT != 0 {
        flags |= HOTKEYF_SHIFT;
    }
    flags as usize
}

fn from_hotkeyf(flags: u32) -> u32 {
    let mut modifiers = 0;
    if flags & HOTKEYF_ALT != 0 {
        modifiers |= hotkey::MOD_ALT;
    }
    if flags & HOTKEYF_CONTROL != 0 {
        modifiers |= hotkey::MOD_CONTROL;
    }
    if flags & HOTKEYF_SHIFT != 0 {
        modifiers |= hotkey::MOD_SHIFT;
    }
    modifiers
}

impl Settings {
    fn select_row(&mut self, index: Option<usize>) {
        self.selected = index.filter(|&i| i < self.rows.len());
        let enabled = self.selected.is_some();
        unsafe {
            let _ =
                windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(self.c.volume, enabled);
        }
        let volume = self.selected.map(|i| self.rows[i].volume).unwrap_or(100);
        send(self.c.volume, TBM_SETPOS, 1, volume as isize);
        self.update_volume_label();
    }

    fn update_volume_label(&self) {
        let text = match self.selected {
            Some(i) => format!("{}%", self.rows[i].volume),
            None => String::new(),
        };
        util::set_window_text(self.c.volume_label, &text);
    }

    fn on_volume_changed(&mut self) {
        if let Some(i) = self.selected {
            let pos = send(self.c.volume, TBM_GETPOS, 0, 0).clamp(0, 200) as u32;
            self.rows[i].volume = pos;
            self.update_volume_label();
        }
    }

    fn combo_index(combo: HWND) -> usize {
        send(combo, CB_GETCURSEL, 0, 0).max(0) as usize
    }

    fn checked(button: HWND) -> bool {
        send(button, BM_GETCHECK, 0, 0) == 1
    }

    /// Reads every control into a new configuration.
    fn collect(&self) -> Result<Config> {
        let mut config = self.base.clone();

        let secs: u32 = util::window_text(self.c.buffer)
            .trim()
            .parse()
            .map_err(|_| anyhow!("The replay length must be a number of seconds."))?;
        if !(config::MIN_BUFFER_SECS..=config::MAX_BUFFER_SECS).contains(&secs) {
            bail!(
                "The replay length must be between {} and {} seconds.",
                config::MIN_BUFFER_SECS,
                config::MAX_BUFFER_SECS
            );
        }
        config.buffer_seconds = secs;

        let raw = send(self.c.hotkey, HKM_GETHOTKEY, 0, 0) as u32;
        let vk = raw & 0xff;
        if vk == 0 {
            bail!("Choose a hotkey: click the hotkey field and press the key combination.");
        }
        let key = Hotkey {
            modifiers: from_hotkeyf((raw >> 8) & 0xff),
            vk,
        };
        config.hotkey = key.to_string();

        let output = util::window_text(self.c.output).trim().to_string();
        if output.is_empty() {
            bail!("Choose a folder for the clips.");
        }
        let output = PathBuf::from(output);
        std::fs::create_dir_all(&output).map_err(|e| {
            anyhow!(
                "The clips folder cannot be created:\n{}\n{e}",
                output.display()
            )
        })?;
        config.output_dir = output;

        config.video.monitor = self
            .monitors
            .get(Self::combo_index(self.c.monitor))
            .cloned()
            .unwrap_or_default();
        config.video.capture_method = CAPTURE_METHODS
            .get(Self::combo_index(self.c.method))
            .map(|(id, _)| id.to_string())
            .unwrap_or_else(|| "dxgi".into());
        config.video.max_height = self
            .resolutions
            .get(Self::combo_index(self.c.resolution))
            .copied()
            .unwrap_or(0);
        config.video.fps = self
            .frame_rates
            .get(Self::combo_index(self.c.fps))
            .copied()
            .unwrap_or(60);
        let bitrate: u32 = util::window_text(self.c.bitrate)
            .trim()
            .parse()
            .map_err(|_| anyhow!("The video bitrate must be a number."))?;
        if !(1..=150).contains(&bitrate) {
            bail!("The video bitrate must be between 1 and 150 Mbps.");
        }
        config.video.bitrate_mbps = bitrate;
        config.video.capture_cursor = Self::checked(self.c.cursor);

        config.audio.system_audio = false;
        config.audio.microphones.clear();
        for (index, row) in self.rows.iter().enumerate() {
            let checked = is_checked(self.c.sources, index);
            match &row.kind {
                RowKind::System => {
                    config.audio.system_audio = checked;
                    config.audio.system_volume = row.volume;
                }
                RowKind::DefaultMicrophone if checked => {
                    config.audio.microphones.push(MicrophoneConfig {
                        id: String::new(),
                        name: "Default microphone".into(),
                        volume: row.volume,
                    })
                }
                RowKind::Microphone(id) if checked => {
                    config.audio.microphones.push(MicrophoneConfig {
                        id: id.clone(),
                        name: row.name.trim_end_matches(" (disconnected)").to_string(),
                        volume: row.volume,
                    })
                }
                _ => {}
            }
        }
        config.audio.separate_tracks = Self::checked(self.c.separate);
        config.audio.bitrate_kbps = crate::audio::aac::SUPPORTED_BITRATES
            .get(Self::combo_index(self.c.audio_bitrate))
            .map(|b| b / 1000)
            .unwrap_or(160);
        config.start_with_windows = Self::checked(self.c.autostart);

        config.sanitize();
        Ok(config)
    }
}

/// Shows the folder picker; returns the chosen folder.
fn pick_folder(owner: HWND, current: &str) -> Result<Option<PathBuf>> {
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
            .context("cannot create the folder picker")?;
    unsafe {
        let options = dialog.GetOptions()?;
        dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
        if !current.is_empty()
            && let Ok(item) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(current), None)
        {
            let _ = dialog.SetFolder(&item);
        }
        if dialog.Show(Some(owner)).is_err() {
            return Ok(None); // cancelled
        }
        let item = dialog.GetResult()?;
        let path = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0 as *const _));
        Ok(Some(PathBuf::from(text?)))
    }
}

enum Action {
    None,
    Close,
    Browse(HWND, String),
    Error(String),
}

unsafe extern "system" fn settings_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let action = match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            if id == IDOK.0 {
                with_state(|s| match s.collect() {
                    Ok(config) => {
                        RESULT.with(|cell| *cell.borrow_mut() = Some(config));
                        s.saved = true;
                        Action::Close
                    }
                    Err(e) => Action::Error(format!("{e:#}")),
                })
                .unwrap_or(Action::None)
            } else if id == IDCANCEL.0 {
                Action::Close
            } else if id == ID_BROWSE {
                with_state(|s| Action::Browse(s.c.output, util::window_text(s.c.output)))
                    .unwrap_or(Action::None)
            } else {
                Action::None
            }
        }
        WM_NOTIFY => {
            let header = unsafe { &*(lparam.0 as *const NMHDR) };
            if header.idFrom == ID_SOURCES as usize && header.code == LVN_ITEMCHANGED {
                let change = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                if change.uChanged.0 & LVIF_STATE_FLAG != 0 {
                    let now_selected = change.uNewState & LVIS_SELECTED.0 != 0;
                    let was_selected = change.uOldState & LVIS_SELECTED.0 != 0;
                    if now_selected && !was_selected {
                        with_state(|s| s.select_row(Some(change.iItem as usize)));
                    }
                }
            }
            Action::None
        }
        WM_HSCROLL => {
            with_state(|s| {
                if lparam.0 == s.c.volume.0 as isize {
                    s.on_volume_changed();
                }
            });
            Action::None
        }
        WM_CLOSE => Action::Close,
        WM_DESTROY => {
            OPEN_HWND.with(|cell| cell.set(0));
            let state = STATE.with(|cell| cell.borrow_mut().take());
            if let Some(state) = state {
                unsafe {
                    let _ = DeleteObject(state.font.into());
                    for icon in state.icons {
                        let _ = DestroyIcon(icon);
                    }
                    let _ = PostMessageW(
                        Some(state.owner),
                        WM_APP_SETTINGS_DONE,
                        WPARAM(usize::from(state.saved)),
                        LPARAM(0),
                    );
                }
                let _ = state.hwnd;
            }
            return LRESULT(0);
        }
        _ => Action::None,
    };

    match action {
        Action::None => {}
        Action::Close => {
            let _ = unsafe { DestroyWindow(hwnd) };
            return LRESULT(0);
        }
        Action::Browse(edit, current) => {
            match pick_folder(hwnd, &current) {
                Ok(Some(folder)) => util::set_window_text(edit, &folder.display().to_string()),
                Ok(None) => {}
                Err(e) => util::error_box(Some(hwnd), &format!("{e:#}")),
            }
            return LRESULT(0);
        }
        Action::Error(text) => {
            util::warning_box(Some(hwnd), &text);
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// LVIF_STATE as a raw flag (the uChanged field of NMLISTVIEW).
const LVIF_STATE_FLAG: u32 = 0x8;
