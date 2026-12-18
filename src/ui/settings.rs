//! Settings window in the style of the Windows 11 settings app: a sidebar
//! with sections and, per section, white cards.
//!
//! The Capture page shows what is being recorded: a live preview of the
//! chosen source, the state of the recording, a gallery of monitors and
//! applications to pick from, and the audio sources with level meters.
//!
//! Real Win32 controls are used for input; titles, descriptions, cards, the
//! preview and the sidebar are painted. Every control belongs to one page
//! and is only visible while that page is shown.
//!
//! The window is modeless and lives on the UI thread. Like the main window,
//! its state sits in a thread-local `RefCell`, and anything modal (message
//! boxes, menus, the folder picker, DestroyWindow) runs only after the
//! state borrow has been released.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DT_CALCRECT,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    DT_WORDBREAK, DeleteDC, DeleteObject, DrawFocusRect, DrawTextW, Ellipse, EndPaint, FW_NORMAL,
    FW_SEMIBOLD, FillRect, FrameRect, GetDC, GetStockObject, GetWindowDC, HALFTONE, HBRUSH, HDC,
    HFONT, HGDIOBJ, InvalidateRect, NULL_PEN, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
    RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RedrawWindow, ReleaseDC, RoundRect,
    SRCCOPY, ScreenToClient, SelectObject, SetBkColor, SetBkMode, SetBrushOrgEx, SetStretchBltMode,
    SetTextColor, StretchBlt, TRANSPARENT,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    CDIS_FOCUS, CDIS_SELECTED, DRAWITEMSTRUCT, HIMAGELIST, HKM_GETHOTKEY, HKM_SETHOTKEY,
    HOTKEY_CLASSW, HOTKEYF_ALT, HOTKEYF_CONTROL, HOTKEYF_SHIFT, ILC_COLOR32, ImageList_Create,
    ImageList_Destroy, ImageList_ReplaceIcon, LIST_VIEW_ITEM_STATE_FLAGS, LVCF_FMT, LVCF_TEXT,
    LVCF_WIDTH, LVCFMT_LEFT, LVCFMT_RIGHT, LVCOLUMNW, LVIF_IMAGE, LVIF_TEXT, LVIR_BOUNDS,
    LVIR_ICON, LVIS_FOCUSED, LVIS_SELECTED, LVIS_STATEIMAGEMASK, LVITEMW, LVM_DELETEALLITEMS,
    LVM_ENSUREVISIBLE, LVM_GETITEMRECT, LVM_GETITEMSTATE, LVM_GETNEXTITEM, LVM_GETSUBITEMRECT,
    LVM_INSERTCOLUMNW, LVM_INSERTITEMW, LVM_SETBKCOLOR, LVM_SETEXTENDEDLISTVIEWSTYLE,
    LVM_SETICONSPACING, LVM_SETIMAGELIST, LVM_SETITEMSTATE, LVM_SETITEMTEXTW, LVM_SETTEXTBKCOLOR,
    LVM_SETTEXTCOLOR, LVN_ITEMCHANGED, LVNI_SELECTED, LVS_AUTOARRANGE, LVS_EX_CHECKBOXES,
    LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT, LVS_ICON, LVS_NOCOLUMNHEADER, LVS_REPORT,
    LVS_SHOWSELALWAYS, LVS_SINGLESEL, LVSIL_NORMAL, LVSIL_SMALL, NM_CLICK, NM_CUSTOMDRAW, NMHDR,
    NMLISTVIEW, NMLVCUSTOMDRAW, ODS_DISABLED, ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED,
    SetWindowTheme, TBM_SETPOS, TBM_SETRANGEMAX, TBM_SETRANGEMIN, TBS_HORZ, TBS_NOTICKS,
    TRACKBAR_CLASSW, UDM_SETPOS32, UDM_SETRANGE32, UDS_ALIGNRIGHT, UDS_ARROWKEYS, UDS_AUTOBUDDY,
    UDS_NOTHOUSANDS, UDS_SETBUDDYINT, UPDOWN_CLASSW, WC_BUTTONW, WC_COMBOBOXW, WC_EDITW,
    WC_LISTVIEWW, WC_STATICW, WM_MOUSELEAVE,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, GetKeyState, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_CONTROL, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
    IShellItem, SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON,
    SHGFI_SMALLICON, SHGetFileInfoW, SIGDN_FILESYSPATH, SetWindowSubclass, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BS_OWNERDRAW, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE,
    CBS_DROPDOWNLIST, CreatePopupMenu, CreateWindowExW, DI_NORMAL, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DrawIconEx, ES_AUTOHSCROLL, ES_NUMBER, GW_CHILD, GW_HWNDNEXT,
    GWL_STYLE, GWLP_USERDATA, GetCaretPos, GetClassNameW, GetClientRect, GetCursorPos, GetParent,
    GetSystemMetrics, GetWindow, GetWindowLongPtrW, GetWindowRect, HICON, HMENU, ICON_BIG,
    ICON_SMALL, IDC_ARROW, IDC_HAND, IDCANCEL, IDOK, IsDialogMessageW, IsHungAppWindow, IsIconic,
    IsWindow, KillTimer, LoadCursorW, MF_DISABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
    PostMessageW, RegisterClassExW, SM_CXICON, SM_CXSCREEN, SM_CXSMICON, SM_CYSCREEN, SW_HIDE,
    SW_SHOW, SW_SHOWNORMAL, SendMessageW, SetCaretPos, SetCursor, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowTextW, ShowWindow, TPM_RETURNCMD, TrackPopupMenu, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX,
    WM_CTLCOLORSTATIC, WM_DESTROY, WM_DRAWITEM, WM_ERASEBKGND, WM_GETFONT, WM_HSCROLL, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_NCPAINT, WM_NOTIFY, WM_PAINT, WM_SETCURSOR, WM_SETICON,
    WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_CONTROLPARENT, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VSCROLL,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use super::icon::{self, IconState};
use super::theme;
use super::util::{self, scale};
use super::{
    WM_APP_CHECK_UPDATE, WM_APP_INSTALL_UPDATE, WM_APP_SETTINGS_APPLY, WM_APP_SETTINGS_DONE,
};
use crate::audio::Meter;
use crate::audio::capture::SourceKind;
use crate::audio::{aac, devices};
use crate::config::{self, ApplicationConfig, Config, MicrophoneConfig};
use crate::engine::{Status, VideoTarget};
use crate::hotkey::{self, Hotkey};
use crate::{d3d, process, update};

const CLASS_NAME: PCWSTR = w!("ClipinSettings");
const TBM_GETPOS: u32 = 0x0400;
/// Static control style: center the text vertically.
const SS_CENTERIMAGE: u32 = 0x200;
const RELEASES_URL: &str = "https://github.com/Buronn/clipin/releases";

// Control ids that need WM_COMMAND / WM_NOTIFY handling.
const ID_BROWSE: i32 = 100;
const ID_SOURCES: i32 = 101;
const ID_VOLUME: i32 = 102;
const ID_VIDEO_LIST: i32 = 103;
const ID_ADD_APP: i32 = 104;
const ID_REMOVE_APP: i32 = 105;
const ID_CHECK_NOW: i32 = 106;
const ID_RELEASE_NOTES: i32 = 107;
const ID_REFRESH: i32 = 108;
const ID_APPLY: i32 = 109;
const ID_UPDATE: i32 = 110;
/// Toggles use ids from here up.
const ID_TOGGLE_BASE: i32 = 200;

/// Drives the level meters and the preview while the Capture page is shown.
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 50;
/// The preview and the recording state refresh every this many ticks.
const SLOW_TICKS: u32 = 5;

// Custom draw stages and results (NMCUSTOMDRAW).
const CDDS_PREPAINT: u32 = 0x1;
const CDDS_ITEMPREPAINT: u32 = 0x10001;
const CDDS_ITEMPOSTPAINT: u32 = 0x10002;
const CDDS_SUBITEM: u32 = 0x20000;
const CDRF_DODEFAULT: isize = 0;
const CDRF_NOTIFYPOSTPAINT: isize = 0x10;
const CDRF_NOTIFYITEMDRAW: isize = 0x20;
const CDRF_NOTIFYSUBITEMDRAW: isize = 0x20;
const CDRF_NEWFONT: isize = 0x2;
/// PrintWindow: client area only, including DirectX content.
const PW_CLIENT_FULL: u32 = 0x1 | 0x2;

// Segoe MDL2 Assets glyphs.
const GLYPH_MONITOR: &str = "\u{E7F4}";
const GLYPH_SPEAKER: &str = "\u{E767}";
const GLYPH_MICROPHONE: &str = "\u{E720}";
const GLYPH_APP: &str = "\u{E71D}";

const RESOLUTIONS: &[(u32, &str)] = &[
    (0, "Native"),
    (2160, "2160p (4K)"),
    (1440, "1440p"),
    (1080, "1080p"),
    (900, "900p"),
    (720, "720p"),
    (480, "480p"),
];
const FRAME_RATES: &[u32] = &[30, 60, 120, 144];
const CAPTURE_METHODS: &[(&str, &str)] = &[
    ("dxgi", "Desktop Duplication"),
    ("wgc", "Windows Graphics Capture"),
];

// Colors. These are the light-theme values; `tone` gives the dark ones.
// The palette is the one of Simple Matrix, so both apps look alike.
pub(super) const BACKGROUND: u32 = rgb(241, 243, 246);
/// Cards, the sidebar and the footer.
pub(super) const CARD: u32 = rgb(255, 255, 255);
pub(super) const CARD_BORDER: u32 = rgb(222, 226, 233);
/// Buttons and other raised parts on a card.
pub(super) const ROW: u32 = rgb(247, 248, 250);
pub(super) const NAV_SELECTED: u32 = rgb(227, 236, 253);
pub(super) const NAV_HOVER: u32 = rgb(236, 239, 243);
pub(super) const BUTTON_PRESSED: u32 = rgb(226, 230, 237);
pub(super) const BUTTON_HOVER_BORDER: u32 = rgb(196, 202, 212);
pub(super) const ACCENT: u32 = rgb(37, 99, 235);
/// Text and icons on NAV_SELECTED.
pub(super) const ACCENT_TEXT: u32 = rgb(29, 78, 216);
pub(super) const TEXT: u32 = rgb(21, 24, 30);
pub(super) const TEXT_SECONDARY: u32 = rgb(89, 97, 112);
pub(super) const TOGGLE_OFF_BORDER: u32 = rgb(140, 148, 160);
pub(super) const TOGGLE_OFF_KNOB: u32 = rgb(100, 108, 122);
pub(super) const PREVIEW_BG: u32 = rgb(14, 16, 20);
pub(super) const PREVIEW_TEXT: u32 = rgb(220, 224, 230);
const RECORDING: u32 = rgb(229, 57, 53);
const IDLE_DOT: u32 = rgb(150, 156, 166);
const WARNING: u32 = rgb(146, 96, 0);
const WARNING_BG: u32 = rgb(254, 243, 199);
pub(super) const DANGER: u32 = rgb(192, 38, 38);
const DANGER_BG: u32 = rgb(254, 226, 226);
const METER_TRACK: u32 = rgb(225, 229, 236);
pub(super) const METER_LOW: u32 = rgb(34, 165, 90);
const METER_HIGH: u32 = rgb(234, 179, 8);
const METER_CLIP: u32 = rgb(220, 38, 38);
/// Text on the accent color. Not pure white: that value is CARD, which
/// `tone` turns dark.
pub(super) const ON_ACCENT: u32 = rgb(255, 255, 254);

/// Every light color that has its own dark counterpart (see `tone`).
#[cfg(test)]
const TONED: [u32; 20] = [
    BACKGROUND,
    CARD,
    CARD_BORDER,
    ROW,
    NAV_SELECTED,
    NAV_HOVER,
    BUTTON_PRESSED,
    BUTTON_HOVER_BORDER,
    ACCENT,
    ACCENT_TEXT,
    TEXT,
    TEXT_SECONDARY,
    TOGGLE_OFF_BORDER,
    TOGGLE_OFF_KNOB,
    WARNING,
    WARNING_BG,
    DANGER,
    DANGER_BG,
    METER_TRACK,
    METER_LOW,
];

pub(super) const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

/// Background of edit boxes in dark mode.
const DARK_INPUT: u32 = rgb(30, 34, 42);
const DARK_INPUT_BORDER: u32 = rgb(70, 78, 92);

thread_local! {
    /// Whether the settings window is painted dark.
    static DARK: Cell<bool> = const { Cell::new(false) };
}

/// Sets whether windows painted with `tone` are dark (the editor shares the
/// palette of the settings window).
pub(super) fn set_dark(dark: bool) {
    DARK.with(|d| d.set(dark));
}

/// The color to paint for a light-theme color: itself in light mode, its
/// dark counterpart in dark mode. Colors that look right on both (the
/// preview, the recording dot) are returned unchanged.
pub(super) fn tone(color: u32) -> u32 {
    if !DARK.with(Cell::get) {
        return color;
    }
    match color {
        BACKGROUND => rgb(15, 17, 21),
        CARD => rgb(23, 26, 32),
        CARD_BORDER => rgb(46, 52, 63),
        ROW => rgb(30, 34, 42),
        NAV_SELECTED => rgb(30, 45, 74),
        NAV_HOVER => rgb(40, 45, 55),
        BUTTON_PRESSED => rgb(48, 54, 66),
        BUTTON_HOVER_BORDER => rgb(70, 78, 92),
        ACCENT => rgb(59, 130, 246),
        ACCENT_TEXT => rgb(138, 184, 255),
        TEXT => rgb(233, 236, 241),
        TEXT_SECONDARY => rgb(155, 163, 176),
        TOGGLE_OFF_BORDER => rgb(110, 118, 132),
        TOGGLE_OFF_KNOB => rgb(200, 205, 214),
        WARNING => rgb(240, 190, 70),
        WARNING_BG => rgb(58, 46, 16),
        DANGER => rgb(248, 113, 113),
        DANGER_BG => rgb(60, 24, 26),
        METER_TRACK => rgb(14, 16, 20),
        METER_LOW => rgb(34, 197, 94),
        other => other,
    }
}

/// Color of the glyph icons in the lists.
fn glyph_color(dim: bool) -> (u8, u8, u8) {
    match (DARK.with(Cell::get), dim) {
        (false, false) => (60, 66, 78),
        (false, true) => (150, 156, 166),
        (true, false) => (215, 220, 228),
        (true, true) => (120, 128, 140),
    }
}

// Layout in 96-DPI pixels.
const CLIENT_W: i32 = 900;
const CLIENT_H: i32 = 716;
const SIDEBAR_W: i32 = 210;
const CONTENT_X: i32 = SIDEBAR_W + 20;
const CONTENT_W: i32 = CLIENT_W - CONTENT_X - 28;
const CONTENT_TOP: i32 = 76;
const FOOTER_H: i32 = 64;
const FOOTER_BUTTON_W: i32 = 100;
const NAV_TOP: i32 = 110;
/// Logo in the sidebar.
const LOGO: i32 = 28;
/// The update box, at the bottom of the sidebar.
const UPDATE_BOX_X: i32 = 12;
const UPDATE_BOX_W: i32 = SIDEBAR_W - 24;
const UPDATE_BOX_BOTTOM: i32 = CLIENT_H - 14;

/// Top of the update box: taller when it has a button or a progress bar.
const fn update_box_top(full: bool) -> i32 {
    UPDATE_BOX_BOTTOM - if full { 118 } else { 72 }
}
const NAV_H: i32 = 40;
const CARD_PAD: i32 = 18;
const CARD_GAP: i32 = 4;
const SECTION_H: i32 = 34;
const FIELD_H: i32 = 28;
const TOGGLE_W: i32 = 40;
const TOGGLE_H: i32 = 20;
// Capture page.
const PREVIEW_X: i32 = CONTENT_X + 12;
const PREVIEW_Y: i32 = CONTENT_TOP + 12;
const PREVIEW_W: i32 = 288;
const PREVIEW_H: i32 = 162;
const PREVIEW_CARD_H: i32 = PREVIEW_H + 24;
const STATUS_X: i32 = PREVIEW_X + PREVIEW_W + 24;
const STATUS_W: i32 = CONTENT_X + CONTENT_W - 16 - STATUS_X;
const VIDEO_LIST_H: i32 = 106;
const AUDIO_LIST_H: i32 = 108;
const AUDIO_CARD_H: i32 = AUDIO_LIST_H + 52;
const LEVEL_COL_W: i32 = 180;
const VOLUME_COL_W: i32 = 70;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    General,
    Capture,
    Quality,
    Updates,
}

const PAGES: [(Page, &str, &str); 4] = [
    (Page::General, "General", "\u{E713}"),
    (Page::Capture, "Capture", "\u{E714}"),
    (Page::Quality, "Quality", "\u{E9E9}"),
    (Page::Updates, "Updates", "\u{E895}"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum FontKind {
    Body,
    Small,
    Section,
    Title,
}

struct Fonts {
    body: HFONT,
    small: HFONT,
    section: HFONT,
    title: HFONT,
    heading: HFONT,
    brand: HFONT,
    /// Semibold small text (the state pill).
    pill: HFONT,
    icon: HFONT,
}

impl Fonts {
    fn new(dpi: u32) -> Self {
        let make = |px: i32, weight: i32, face: PCWSTR| unsafe {
            CreateFontW(
                -scale(px, dpi),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                face,
            )
        };
        let normal = FW_NORMAL.0 as i32;
        let semibold = FW_SEMIBOLD.0 as i32;
        Self {
            body: make(14, normal, w!("Segoe UI")),
            small: make(12, normal, w!("Segoe UI")),
            section: make(14, semibold, w!("Segoe UI")),
            title: make(22, semibold, w!("Segoe UI")),
            heading: make(17, semibold, w!("Segoe UI")),
            brand: make(17, semibold, w!("Segoe UI")),
            pill: make(12, semibold, w!("Segoe UI")),
            icon: make(16, normal, w!("Segoe MDL2 Assets")),
        }
    }

    fn get(&self, kind: FontKind) -> HFONT {
        match kind {
            FontKind::Body => self.body,
            FontKind::Small => self.small,
            FontKind::Section => self.section,
            FontKind::Title => self.title,
        }
    }

    fn delete(&self) {
        for font in [
            self.body,
            self.small,
            self.section,
            self.title,
            self.heading,
            self.brand,
            self.pill,
            self.icon,
        ] {
            let _ = unsafe { DeleteObject(font.into()) };
        }
    }
}

/// A painted label.
struct Text {
    page: Page,
    rect: RECT,
    text: String,
    font: FontKind,
    color: u32,
    wrap: bool,
}

/// A painted white card.
struct Card {
    page: Page,
    rect: RECT,
}

/// What the main window passes when opening the settings.
pub struct Input {
    pub config: Config,
    pub owner: HWND,
}

/// A running application with a window.
#[derive(Clone)]
struct AppEntry {
    exe: String,
    /// Full path of the executable (for its icon).
    path: String,
    /// Product name, or the executable name without ".exe".
    label: String,
}

/// What the video can follow.
#[derive(Clone, Debug)]
enum VideoChoice {
    /// GDI device name of a monitor ("" only when no monitor could be listed).
    Monitor(String),
    /// Executable whose window is recorded.
    App(String),
}

impl PartialEq for VideoChoice {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Monitor(a), Self::Monitor(b)) | (Self::App(a), Self::App(b)) => {
                a.eq_ignore_ascii_case(b)
            }
            _ => false,
        }
    }
}

/// One tile of the video source gallery.
struct VideoItem {
    choice: VideoChoice,
    label: String,
    primary: bool,
    /// Monitor area on the virtual desktop (monitors only).
    screen: RECT,
    /// Executable path, when the application is running.
    path: Option<String>,
}

#[derive(Clone, PartialEq)]
enum RowKind {
    System,
    DefaultMicrophone,
    Microphone {
        id: String,
        name: String,
        connected: bool,
    },
    Application(String),
}

struct SourceRow {
    kind: RowKind,
    volume: u32,
    checked: bool,
}

/// What the level column of an audio row shows.
#[derive(Clone, Copy, PartialEq)]
enum MeterView {
    /// The recording does not include this source.
    Idle,
    /// Included, but not capturing (device missing, application closed).
    Unavailable,
    /// Peak level, 0.0 to 1.0, with a slow fall.
    Level(f32),
}

/// The recording state shown next to the preview.
#[derive(Default)]
struct Live {
    /// Whether the state has been read at least once.
    known: bool,
    recording: bool,
    error: Option<String>,
    target: VideoTarget,
    video_info: String,
}

struct Controls {
    buffer: HWND,
    hotkey: HWND,
    output: HWND,
    autostart: HWND,
    save_sound: HWND,
    theme: HWND,
    video_list: HWND,
    method: HWND,
    resolution: HWND,
    fps: HWND,
    bitrate: HWND,
    cursor: HWND,
    sources: HWND,
    volume: HWND,
    volume_label: HWND,
    add_app: HWND,
    separate: HWND,
    audio_bitrate: HWND,
    check_updates: HWND,
}

struct Settings {
    hwnd: HWND,
    owner: HWND,
    dpi: u32,
    fonts: Fonts,
    /// Window icons (small, big) and the logo of the sidebar.
    icons: [HICON; 3],
    card_brush: HBRUSH,
    /// Background of edit boxes and drop-down lists (dark mode only).
    input_brush: HBRUSH,
    base: Config,
    page: Page,
    hover: Option<usize>,
    /// The update state shown in the sidebar, and its button.
    update_phase: update::Phase,
    update_button: HWND,
    tracking_mouse: bool,
    texts: Vec<Text>,
    cards: Vec<Card>,
    page_controls: Vec<(Page, HWND)>,
    resolutions: Vec<u32>,
    frame_rates: Vec<u32>,
    apps: Vec<AppEntry>,
    video_items: Vec<VideoItem>,
    video_selected: usize,
    /// Tile of what the recording captures right now.
    recorded_item: Option<usize>,
    rows: Vec<SourceRow>,
    selected: Option<usize>,
    status: Option<Arc<Status>>,
    meters: Vec<(SourceKind, Arc<Meter>)>,
    views: Vec<MeterView>,
    live: Live,
    ticks: u32,
    /// Window shown in the preview when an application is selected.
    preview_hwnd: Option<HWND>,
    /// Slow ticks until the next search for that window.
    preview_lookup: u32,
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
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&class) } == 0 {
        bail!("cannot register the settings window class");
    }
    Ok(())
}

/// Lets the settings window handle Tab, Enter, Escape and Ctrl+Tab.
pub fn is_dialog_message(msg: &MSG) -> bool {
    let raw = OPEN_HWND.with(Cell::get);
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as _);
    let ours = msg.hwnd == hwnd || unsafe { GetParent(msg.hwnd) }.is_ok_and(|p| p == hwnd);
    if ours
        && msg.message == WM_KEYDOWN
        && msg.wParam.0 == usize::from(VK_TAB.0)
        && unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0
    {
        let back = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
        with_state(|s| {
            let index = PAGES.iter().position(|(p, _, _)| *p == s.page).unwrap_or(0);
            let next = if back {
                (index + PAGES.len() - 1) % PAGES.len()
            } else {
                (index + 1) % PAGES.len()
            };
            s.show_page(PAGES[next].0);
        });
        return true;
    }
    unsafe { IsDialogMessageW(hwnd, msg) }.as_bool()
}

/// The configuration produced by the last "Save" or "Apply".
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
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
    let ex_style = WS_EX_CONTROLPARENT;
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
            w!("Clipin Settings"),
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

    let state = match build(hwnd, instance, dpi, input) {
        Ok(state) => state,
        Err(e) => {
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(e);
        }
    };
    STATE.with(|cell| *cell.borrow_mut() = Some(state));
    OPEN_HWND.with(|cell| cell.set(hwnd.0 as isize));
    with_state(|s| {
        s.apply_theme();
        s.poll_update();
        s.show_page(Page::Capture);
    });
    unsafe {
        let _ = SetTimer(Some(hwnd), TIMER_ID, TIMER_MS, None);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

fn send(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wparam)), Some(LPARAM(lparam))) }.0
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Lays out one page from top to bottom.
struct Builder<'a> {
    parent: HWND,
    instance: HINSTANCE,
    dpi: u32,
    font: HFONT,
    page: Page,
    y: i32,
    texts: &'a mut Vec<Text>,
    cards: &'a mut Vec<Card>,
    controls: &'a mut Vec<(Page, HWND)>,
    next_toggle: i32,
}

/// Where a row's control goes.
struct Slot {
    /// Right edge of the control area.
    right: i32,
    /// Vertical center of the row.
    center: i32,
}

impl Slot {
    fn x(&self, width: i32) -> i32 {
        self.right - width
    }
    fn y(&self, height: i32) -> i32 {
        self.center - height / 2
    }
}

impl Builder<'_> {
    fn begin_page(&mut self, page: Page, title: &str) {
        self.page = page;
        self.y = CONTENT_TOP;
        self.text(
            rect(CONTENT_X, 22, CONTENT_W, 40),
            title,
            FontKind::Title,
            TEXT,
            false,
        );
    }

    fn text(&mut self, rect: RECT, text: &str, font: FontKind, color: u32, wrap: bool) {
        self.texts.push(Text {
            page: self.page,
            rect,
            text: text.to_string(),
            font,
            color,
            wrap,
        });
    }

    fn section(&mut self, title: &str) {
        if self.y > CONTENT_TOP {
            self.y += 10;
        }
        self.text(
            rect(CONTENT_X + 2, self.y + 6, CONTENT_W, 22),
            title,
            FontKind::Section,
            TEXT,
            false,
        );
        self.y += SECTION_H;
    }

    /// A section title with buttons (label, width, id) on the right.
    fn section_with_buttons(
        &mut self,
        title: &str,
        buttons: &[(&str, i32, i32)],
    ) -> Result<Vec<HWND>> {
        if self.y > CONTENT_TOP {
            self.y += 10;
        }
        self.text(
            rect(CONTENT_X + 2, self.y + 6, CONTENT_W / 2, 22),
            title,
            FontKind::Section,
            TEXT,
            false,
        );
        let mut right = CONTENT_X + CONTENT_W;
        let mut made = Vec::new();
        for (label, width, id) in buttons.iter().rev() {
            right -= width;
            made.push(self.button(label, right, self.y, *width, *id)?);
            right -= 8;
        }
        made.reverse();
        self.y += SECTION_H;
        Ok(made)
    }

    /// A card with a title, an optional description and room on the right
    /// for a control `control_w` wide.
    fn row(&mut self, title: &str, description: &str, control_w: i32) -> Slot {
        let text_w = CONTENT_W - 2 * CARD_PAD - control_w - 24;
        // About 6 px per character of the small font (rounded up).
        let lines = if description.is_empty() {
            0
        } else {
            ((description.chars().count() as i32 * 6) / text_w.max(1) + 1).min(3)
        };
        let height = if lines == 0 { 50 } else { 46 + lines * 16 };
        let top = self.y;
        self.cards.push(Card {
            page: self.page,
            rect: rect(CONTENT_X, top, CONTENT_W, height),
        });
        let title_top = if lines == 0 { top + 15 } else { top + 13 };
        self.text(
            rect(CONTENT_X + CARD_PAD, title_top, text_w, 20),
            title,
            FontKind::Body,
            TEXT,
            false,
        );
        if lines > 0 {
            self.text(
                rect(CONTENT_X + CARD_PAD, top + 34, text_w, lines * 16 + 2),
                description,
                FontKind::Small,
                TEXT_SECONDARY,
                true,
            );
        }
        self.y += height + CARD_GAP;
        Slot {
            right: CONTENT_X + CONTENT_W - CARD_PAD,
            center: top + height / 2,
        }
    }

    /// A card holding a free-form block of `height` pixels.
    fn block(&mut self, height: i32) -> RECT {
        let r = rect(CONTENT_X, self.y, CONTENT_W, height);
        self.cards.push(Card {
            page: self.page,
            rect: r,
        });
        self.y += height + CARD_GAP;
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn make(
        &mut self,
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
                WS_CHILD | WINDOW_STYLE(style),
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
        self.controls.push((self.page, hwnd));
        Ok(hwnd)
    }

    fn combo(&mut self, slot: &Slot, w: i32, items: &[String], selected: usize) -> Result<HWND> {
        self.combo_at(slot.x(w), slot.y(FIELD_H) + 1, w, items, selected)
    }

    fn combo_at(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        items: &[String],
        selected: usize,
    ) -> Result<HWND> {
        let combo = self.make(
            WC_COMBOBOXW,
            "",
            CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | WS_TABSTOP.0,
            x,
            y,
            w,
            300,
            0,
        )?;
        for item in items {
            let text = HSTRING::from(item.as_str());
            send(combo, CB_ADDSTRING, 0, text.as_ptr() as isize);
        }
        if selected < items.len() {
            send(combo, CB_SETCURSEL, selected, 0);
        }
        Ok(combo)
    }

    fn number(&mut self, slot: &Slot, value: u32, min: i32, max: i32) -> Result<HWND> {
        let edit = self.make(
            WC_EDITW,
            &value.to_string(),
            ES_NUMBER as u32 | ES_AUTOHSCROLL as u32 | WS_BORDER.0 | WS_TABSTOP.0,
            slot.x(96),
            slot.y(FIELD_H),
            96,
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

    fn button(&mut self, text: &str, x: i32, y: i32, w: i32, id: i32) -> Result<HWND> {
        self.push_button(text, x, y, w, FIELD_H + 2, id)
    }

    /// A push button painted by the window (rounded, with a hover state).
    fn push_button(&mut self, text: &str, x: i32, y: i32, w: i32, h: i32, id: i32) -> Result<HWND> {
        let button = self.make(
            WC_BUTTONW,
            text,
            BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            x,
            y,
            w,
            h,
            id,
        )?;
        let _ = unsafe { SetWindowSubclass(button, Some(button_proc), 2, 0) };
        Ok(button)
    }

    /// An on/off switch (owner-drawn button; state in GWLP_USERDATA).
    fn toggle(&mut self, slot: &Slot, on: bool) -> Result<HWND> {
        let id = self.next_toggle;
        self.next_toggle += 1;
        let toggle = self.make(
            WC_BUTTONW,
            "",
            BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            slot.x(TOGGLE_W + 44),
            slot.y(TOGGLE_H + 4),
            TOGGLE_W + 44,
            TOGGLE_H + 4,
            id,
        )?;
        set_toggle(toggle, on);
        Ok(toggle)
    }
}

fn set_toggle(toggle: HWND, on: bool) {
    unsafe { SetWindowLongPtrW(toggle, GWLP_USERDATA, isize::from(on)) };
    let _ = unsafe { InvalidateRect(Some(toggle), None, true) };
}

fn toggle_on(toggle: HWND) -> bool {
    (unsafe { GetWindowLongPtrW(toggle, GWLP_USERDATA) }) != 0
}

fn build(hwnd: HWND, instance: HINSTANCE, dpi: u32, input: Input) -> Result<Settings> {
    let config = input.config;
    let fonts = Fonts::new(dpi);
    let mut texts = Vec::new();
    let mut cards = Vec::new();
    let mut page_controls = Vec::new();
    let mut b = Builder {
        parent: hwnd,
        instance,
        dpi,
        font: fonts.body,
        page: Page::General,
        y: CONTENT_TOP,
        texts: &mut texts,
        cards: &mut cards,
        controls: &mut page_controls,
        next_toggle: ID_TOGGLE_BASE,
    };

    let icons = [
        icon::create(
            unsafe { GetSystemMetrics(SM_CXSMICON) },
            IconState::Recording,
        ),
        icon::create(unsafe { GetSystemMetrics(SM_CXICON) }, IconState::Recording),
        icon::create(scale(LOGO, dpi), IconState::Recording),
    ];
    send(hwnd, WM_SETICON, ICON_SMALL as usize, icons[0].0 as isize);
    send(hwnd, WM_SETICON, ICON_BIG as usize, icons[1].0 as isize);

    // General -----------------------------------------------------------
    b.begin_page(Page::General, "General");
    b.section("Recording");
    let slot = b.row(
        "Replay length",
        &format!(
            "Seconds kept in memory and saved in each clip ({}-{}).",
            config::MIN_BUFFER_SECS,
            config::MAX_BUFFER_SECS
        ),
        96,
    );
    let buffer = b.number(
        &slot,
        config.buffer_seconds,
        config::MIN_BUFFER_SECS as i32,
        config::MAX_BUFFER_SECS as i32,
    )?;
    let slot = b.row(
        "Save clip hotkey",
        "Click the field and press the new key combination.",
        180,
    );
    let hotkey = b.make(
        HOTKEY_CLASSW,
        "",
        WS_BORDER.0 | WS_TABSTOP.0,
        slot.x(180),
        slot.y(FIELD_H),
        180,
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
    let _ = unsafe { SetWindowSubclass(hotkey, Some(hotkey_proc), 1, 0) };
    let slot = b.row("Clips folder", "", 380);
    let output = b.make(
        WC_EDITW,
        &config.output_dir.display().to_string(),
        ES_AUTOHSCROLL as u32 | WS_BORDER.0 | WS_TABSTOP.0,
        slot.x(380),
        slot.y(FIELD_H),
        290,
        FIELD_H,
        0,
    )?;
    b.button("Browse...", slot.x(84), slot.y(FIELD_H + 2), 84, ID_BROWSE)?;
    let slot = b.row(
        "Sound when a clip is saved",
        "A short chime, heard even in full-screen games that hide notifications.",
        TOGGLE_W + 44,
    );
    let save_sound = b.toggle(&slot, config.save_sound)?;
    b.section("Startup");
    let slot = b.row(
        "Start with Windows",
        "Begin recording in the background when you sign in.",
        TOGGLE_W + 44,
    );
    let autostart = b.toggle(&slot, config.start_with_windows)?;
    b.section("Appearance");
    let slot = b.row(
        "Theme",
        "Light or dark, or the app mode chosen in the Windows settings.",
        200,
    );
    let theme_labels: Vec<String> = theme::THEMES.iter().map(|(_, l)| l.to_string()).collect();
    let theme_index = theme::THEMES
        .iter()
        .position(|(id, _)| *id == config.theme)
        .unwrap_or(0);
    let theme = b.combo(&slot, 200, &theme_labels, theme_index)?;

    // Capture -----------------------------------------------------------
    b.begin_page(Page::Capture, "Capture");
    // The preview card is painted (see paint_capture).
    b.block(PREVIEW_CARD_H);
    b.section_with_buttons("Video source", &[("Refresh", 90, ID_REFRESH)])?;
    let card = b.block(VIDEO_LIST_H + 12);
    let video_list = b.make(
        WC_LISTVIEWW,
        "",
        LVS_ICON | LVS_AUTOARRANGE | LVS_SINGLESEL | LVS_SHOWSELALWAYS | WS_TABSTOP.0,
        card.left + 6,
        card.top + 6,
        CONTENT_W - 12,
        VIDEO_LIST_H,
        ID_VIDEO_LIST,
    )?;
    let _ = unsafe { SetWindowTheme(video_list, w!("Explorer"), PCWSTR::null()) };
    let ex = LVS_EX_DOUBLEBUFFER as isize;
    send(video_list, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex);
    let spacing = (scale(76, dpi) << 16) | scale(110, dpi);
    send(video_list, LVM_SETICONSPACING, 0, spacing as isize);

    let buttons = b.section_with_buttons(
        "Audio sources",
        &[
            ("Add application...", 140, ID_ADD_APP),
            ("Remove", 84, ID_REMOVE_APP),
        ],
    )?;
    let add_app = buttons.first().copied().unwrap_or_default();
    let card = b.block(AUDIO_CARD_H);
    let list_w = CONTENT_W - 12;
    let sources = b.make(
        WC_LISTVIEWW,
        "",
        LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | LVS_NOCOLUMNHEADER | WS_TABSTOP.0,
        card.left + 6,
        card.top + 6,
        list_w,
        AUDIO_LIST_H,
        ID_SOURCES,
    )?;
    let _ = unsafe { SetWindowTheme(sources, w!("Explorer"), PCWSTR::null()) };
    let ex = (LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize;
    send(sources, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex);
    let columns = [
        (
            "Source",
            list_w - LEVEL_COL_W - VOLUME_COL_W - 22,
            LVCFMT_LEFT,
        ),
        ("Level", LEVEL_COL_W, LVCFMT_LEFT),
        ("Volume", VOLUME_COL_W, LVCFMT_RIGHT),
    ];
    for (index, (title, width, format)) in columns.into_iter().enumerate() {
        let mut text = wide(title);
        let column = LVCOLUMNW {
            mask: LVCF_WIDTH | LVCF_TEXT | LVCF_FMT,
            fmt: format,
            cx: scale(width, dpi),
            pszText: PWSTR(text.as_mut_ptr()),
            ..Default::default()
        };
        send(
            sources,
            LVM_INSERTCOLUMNW,
            index,
            &column as *const _ as isize,
        );
    }
    let row_top = card.top + AUDIO_LIST_H + 12;
    b.text(
        rect(CONTENT_X + 12, row_top, 300, 30),
        "Volume of the selected source",
        FontKind::Body,
        TEXT,
        false,
    );
    let volume = b.make(
        TRACKBAR_CLASSW,
        "",
        TBS_HORZ | TBS_NOTICKS | WS_TABSTOP.0,
        CONTENT_X + CONTENT_W - 12 - 48 - 4 - 220,
        row_top,
        220,
        30,
        ID_VOLUME,
    )?;
    send(volume, TBM_SETRANGEMIN, 0, 0);
    send(volume, TBM_SETRANGEMAX, 1, 200);
    let volume_label = b.make(
        WC_STATICW,
        "",
        SS_CENTERIMAGE,
        CONTENT_X + CONTENT_W - 12 - 48,
        row_top + 4,
        48,
        22,
        0,
    )?;

    // Quality -----------------------------------------------------------
    b.begin_page(Page::Quality, "Quality");
    b.section("Video");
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
    let mut frame_rates = FRAME_RATES.to_vec();
    if !frame_rates.contains(&config.video.fps) {
        frame_rates.push(config.video.fps);
    }
    let fps_labels: Vec<String> = frame_rates.iter().map(|f| format!("{f} fps")).collect();
    let fps_index = frame_rates
        .iter()
        .position(|&f| f == config.video.fps)
        .unwrap_or(1);
    let slot = b.row(
        "Resolution and frame rate",
        "Scaled down on the GPU, keeping the aspect ratio.",
        150 + 8 + 110,
    );
    let resolution = b.combo_at(
        slot.x(150 + 8 + 110),
        slot.y(FIELD_H) + 1,
        150,
        &resolution_labels,
        resolution_index,
    )?;
    let fps = b.combo(&slot, 110, &fps_labels, fps_index)?;
    let slot = b.row(
        "Bitrate (Mbps)",
        "Higher looks better and uses more memory and disk.",
        96,
    );
    let bitrate = b.number(&slot, config.video.bitrate_mbps, 1, 150)?;
    let slot = b.row(
        "Capture method",
        "Desktop Duplication has no border. Graphics Capture also sees covered windows.",
        240,
    );
    let method_labels: Vec<String> = CAPTURE_METHODS.iter().map(|(_, l)| l.to_string()).collect();
    let method_index = CAPTURE_METHODS
        .iter()
        .position(|(id, _)| *id == config.video.capture_method)
        .unwrap_or(0);
    let method = b.combo(&slot, 240, &method_labels, method_index)?;
    let slot = b.row("Show the mouse cursor", "", TOGGLE_W + 44);
    let cursor = b.toggle(&slot, config.video.capture_cursor)?;

    b.section("Audio");
    let slot = b.row(
        "Separate tracks",
        "Track 1 is the mix; each source also gets its own track, for editing.",
        TOGGLE_W + 44,
    );
    let separate = b.toggle(&slot, config.audio.separate_tracks)?;
    let bitrate_labels: Vec<String> = aac::SUPPORTED_BITRATES
        .iter()
        .map(|b| format!("{} kbps", b / 1000))
        .collect();
    let bitrate_index = aac::SUPPORTED_BITRATES
        .iter()
        .position(|&b| b == config.audio.bitrate_kbps * 1000)
        .unwrap_or(2);
    let slot = b.row("Audio quality", "AAC bitrate of every track.", 140);
    let audio_bitrate = b.combo(&slot, 140, &bitrate_labels, bitrate_index)?;

    // Updates -----------------------------------------------------------
    b.begin_page(Page::Updates, "Updates");
    b.section("Clipin");
    let slot = b.row(
        &format!("Version {}", update::CURRENT_VERSION),
        "github.com/Buronn/clipin",
        130,
    );
    b.button(
        "Release notes",
        slot.x(130),
        slot.y(FIELD_H + 2),
        130,
        ID_RELEASE_NOTES,
    )?;
    let slot = b.row(
        "Check for updates automatically",
        "Once a day. Clipin tells you when a new version is ready and installs it when \
         you choose to.",
        TOGGLE_W + 44,
    );
    let check_updates = b.toggle(&slot, config.check_updates)?;
    let slot = b.row(
        "Check now",
        "The result appears at the bottom of the sidebar.",
        130,
    );
    b.button(
        "Check now",
        slot.x(130),
        slot.y(FIELD_H + 2),
        130,
        ID_CHECK_NOW,
    )?;

    // Footer (on every page) --------------------------------------------
    let footer_y = CLIENT_H - FOOTER_H + (FOOTER_H - 32) / 2;
    let footer_x = |slot_from_right: i32| {
        CLIENT_W - 28 - FOOTER_BUTTON_W - slot_from_right * (FOOTER_BUTTON_W + 8)
    };
    let save = b.push_button("Save", footer_x(2), footer_y, FOOTER_BUTTON_W, 32, IDOK.0)?;
    let cancel = b.push_button(
        "Cancel",
        footer_x(1),
        footer_y,
        FOOTER_BUTTON_W,
        32,
        IDCANCEL.0,
    )?;
    let apply = b.push_button(
        "Apply",
        footer_x(0),
        footer_y,
        FOOTER_BUTTON_W,
        32,
        ID_APPLY,
    )?;
    // The update button of the sidebar; shown when there is an update.
    let update_button = b.push_button(
        "Update",
        UPDATE_BOX_X + 12,
        update_box_top(true) + 74,
        UPDATE_BOX_W - 24,
        32,
        ID_UPDATE,
    )?;
    page_controls.retain(|(_, h)| *h != update_button);
    // Footer buttons are not tied to a page.
    let footer = [save, cancel, apply];
    page_controls.retain(|(_, h)| !footer.contains(h));
    for control in footer {
        unsafe {
            let _ = ShowWindow(control, SW_SHOW);
        }
    }

    let apps = running_apps();
    let video_items = video_items(&apps, &config, None);
    let base_choice = choice_from_config(&config, &video_items);
    let video_selected = index_of(&video_items, &base_choice).unwrap_or(0);

    let card_brush = unsafe { CreateSolidBrush(COLORREF(CARD)) };
    let input_brush = unsafe { CreateSolidBrush(COLORREF(DARK_INPUT)) };
    let mut state = Settings {
        hwnd,
        owner: input.owner,
        dpi,
        fonts,
        icons,
        card_brush,
        input_brush,
        rows: source_rows(&config),
        base: config,
        page: Page::Capture,
        hover: None,
        update_phase: update::Phase::Idle,
        update_button,
        tracking_mouse: false,
        texts,
        cards,
        page_controls,
        resolutions,
        frame_rates,
        apps,
        video_items,
        video_selected,
        recorded_item: None,
        selected: None,
        status: None,
        meters: Vec::new(),
        views: Vec::new(),
        live: Live::default(),
        ticks: 0,
        preview_hwnd: None,
        preview_lookup: 0,
        saved: false,
        c: Controls {
            buffer,
            hotkey,
            output,
            autostart,
            save_sound,
            theme,
            video_list,
            method,
            resolution,
            fps,
            bitrate,
            cursor,
            sources,
            volume,
            volume_label,
            add_app,
            separate,
            audio_bitrate,
            check_updates,
        },
    };
    state.fill_video_list();
    state.fill_source_list();
    Ok(state)
}

/// Applications with a visible window, one entry per executable.
fn running_apps() -> Vec<AppEntry> {
    let mut windows = process::list_windows();
    windows.retain(|w| !w.exe.eq_ignore_ascii_case("explorer.exe") && w.area > 0);
    let mut apps: Vec<AppEntry> = Vec::new();
    for window in windows {
        if apps.iter().any(|a| a.exe.eq_ignore_ascii_case(&window.exe)) {
            continue;
        }
        let label =
            process::file_description(&window.path).unwrap_or_else(|| exe_stem(&window.exe));
        apps.push(AppEntry {
            exe: window.exe,
            path: window.path,
            label,
        });
    }
    apps.sort_by_key(|a| a.label.to_lowercase());
    apps
}

fn exe_stem(exe: &str) -> String {
    match exe.len().checked_sub(4) {
        Some(cut) if exe.is_char_boundary(cut) && exe[cut..].eq_ignore_ascii_case(".exe") => {
            exe[..cut].to_string()
        }
        _ => exe.to_string(),
    }
}

/// The video source gallery: every monitor, then every application with a
/// window, plus the configured application and `keep` if they are closed.
fn video_items(apps: &[AppEntry], config: &Config, keep: Option<&VideoChoice>) -> Vec<VideoItem> {
    let monitors = d3d::list_monitors().unwrap_or_default();
    let mut items: Vec<VideoItem> = monitors
        .iter()
        .map(|m| {
            let short = m.output_name.trim_start_matches(r"\\.\");
            let number = short
                .strip_prefix("DISPLAY")
                .map(|n| format!("Display {n}"))
                .unwrap_or_else(|| short.to_string());
            let label = if m.primary && monitors.len() > 1 {
                format!("{number} (main)")
            } else {
                number
            };
            VideoItem {
                choice: VideoChoice::Monitor(m.output_name.clone()),
                label,
                primary: m.primary,
                screen: rect(m.origin.0, m.origin.1, m.width as i32, m.height as i32),
                path: None,
            }
        })
        .collect();
    if items.is_empty() {
        items.push(VideoItem {
            choice: VideoChoice::Monitor(String::new()),
            label: "Main display".into(),
            primary: true,
            screen: rect(0, 0, unsafe { GetSystemMetrics(SM_CXSCREEN) }, unsafe {
                GetSystemMetrics(SM_CYSCREEN)
            }),
            path: None,
        });
    }
    for app in apps {
        items.push(VideoItem {
            choice: VideoChoice::App(app.exe.clone()),
            label: app.label.clone(),
            primary: false,
            screen: RECT::default(),
            path: Some(app.path.clone()),
        });
    }
    let configured = config.video.window_app.trim();
    let mut closed: Vec<String> = Vec::new();
    if !configured.is_empty() {
        closed.push(configured.to_string());
    }
    if let Some(VideoChoice::App(exe)) = keep {
        closed.push(exe.clone());
    }
    for exe in closed {
        let choice = VideoChoice::App(exe.clone());
        if index_of(&items, &choice).is_none() {
            items.push(VideoItem {
                choice,
                label: format!("{} (closed)", exe_stem(&exe)),
                primary: false,
                screen: RECT::default(),
                path: None,
            });
        }
    }
    items
}

fn index_of(items: &[VideoItem], choice: &VideoChoice) -> Option<usize> {
    items.iter().position(|i| i.choice == *choice)
}

/// The gallery choice that matches a configuration.
fn choice_from_config(config: &Config, items: &[VideoItem]) -> VideoChoice {
    let app = config.video.window_app.trim();
    if !app.is_empty() {
        return VideoChoice::App(app.to_string());
    }
    let wanted = config.video.monitor.trim();
    let found = if wanted.is_empty() {
        items.iter().find(|i| i.primary)
    } else {
        items
            .iter()
            .find(|i| i.choice == VideoChoice::Monitor(wanted.to_string()))
            .or_else(|| items.iter().find(|i| i.primary))
    };
    found
        .map(|i| i.choice.clone())
        .unwrap_or_else(|| VideoChoice::Monitor(String::new()))
}

/// Rows of the audio source list: system audio, default microphone, every
/// connected microphone, configured microphones that are not connected
/// now, and configured applications.
fn source_rows(config: &Config) -> Vec<SourceRow> {
    let mut rows = vec![SourceRow {
        kind: RowKind::System,
        volume: config.audio.system_volume,
        checked: config.audio.system_audio,
    }];
    let mic = |id: &str| config.audio.microphones.iter().find(|m| m.id == id);
    rows.push(SourceRow {
        kind: RowKind::DefaultMicrophone,
        volume: mic("").map(|m| m.volume).unwrap_or(100),
        checked: mic("").is_some(),
    });
    let connected = devices::list_microphones().unwrap_or_default();
    for device in &connected {
        rows.push(SourceRow {
            kind: RowKind::Microphone {
                id: device.id.clone(),
                name: device.name.clone(),
                connected: true,
            },
            volume: mic(&device.id).map(|m| m.volume).unwrap_or(100),
            checked: mic(&device.id).is_some(),
        });
    }
    for m in &config.audio.microphones {
        if !m.id.is_empty() && !connected.iter().any(|d| d.id == m.id) {
            rows.push(SourceRow {
                kind: RowKind::Microphone {
                    id: m.id.clone(),
                    name: m.name.clone(),
                    connected: false,
                },
                volume: m.volume,
                checked: true,
            });
        }
    }
    for app in &config.audio.applications {
        rows.push(SourceRow {
            kind: RowKind::Application(app.exe.clone()),
            volume: app.volume,
            checked: true,
        });
    }
    rows
}

fn row_matches(kind: &RowKind, source: &SourceKind) -> bool {
    match (kind, source) {
        (RowKind::System, SourceKind::System) => true,
        (RowKind::DefaultMicrophone, SourceKind::Microphone { id }) => id.is_empty(),
        (RowKind::Microphone { id: row_id, .. }, SourceKind::Microphone { id }) => row_id == id,
        (RowKind::Application(row_exe), SourceKind::Application { exe }) => {
            row_exe.eq_ignore_ascii_case(exe)
        }
        _ => false,
    }
}

fn set_item_state(list: HWND, index: usize, state: u32, mask: u32) {
    let item = LVITEMW {
        stateMask: LIST_VIEW_ITEM_STATE_FLAGS(mask),
        state: LIST_VIEW_ITEM_STATE_FLAGS(state),
        ..Default::default()
    };
    send(list, LVM_SETITEMSTATE, index, &item as *const _ as isize);
}

fn set_subitem_text(list: HWND, index: usize, subitem: i32, text: &str) {
    let mut text = wide(text);
    let item = LVITEMW {
        iSubItem: subitem,
        pszText: PWSTR(text.as_mut_ptr()),
        ..Default::default()
    };
    send(list, LVM_SETITEMTEXTW, index, &item as *const _ as isize);
}

fn insert_item(list: HWND, index: usize, text: &str, image: i32) {
    let mut text = wide(text);
    let item = LVITEMW {
        mask: LVIF_TEXT | LVIF_IMAGE,
        iItem: index as i32,
        pszText: PWSTR(text.as_mut_ptr()),
        iImage: image,
        ..Default::default()
    };
    send(list, LVM_INSERTITEMW, 0, &item as *const _ as isize);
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

/// Bounds of a list view subitem (report view), in list client pixels.
fn subitem_rect(list: HWND, index: usize, subitem: i32) -> Option<RECT> {
    let mut r = RECT {
        top: subitem,
        left: 0, // LVIR_BOUNDS
        ..Default::default()
    };
    (send(list, LVM_GETSUBITEMRECT, index, &mut r as *mut _ as isize) != 0).then_some(r)
}

/// An image list of `size` pixel icons. Each icon is destroyed once added.
fn image_list(size: i32, icons: &[HICON]) -> HIMAGELIST {
    let list = unsafe { ImageList_Create(size, size, ILC_COLOR32, icons.len() as i32, 4) };
    for &icon in icons {
        if !icon.is_invalid() {
            unsafe {
                ImageList_ReplaceIcon(list, -1, icon);
                let _ = DestroyIcon(icon);
            }
        }
    }
    list
}

/// Sets a list view image list and destroys the one it replaces.
fn set_image_list(list: HWND, which: u32, images: HIMAGELIST) {
    let old = send(list, LVM_SETIMAGELIST, which as usize, images.0);
    if old != 0 {
        let _ = unsafe { ImageList_Destroy(Some(HIMAGELIST(old as _))) };
    }
}

/// The shell icon of an executable.
fn file_icon(path: &str, small: bool) -> Option<HICON> {
    let mut info = SHFILEINFOW::default();
    let size = if small {
        SHGFI_SMALLICON
    } else {
        SHGFI_LARGEICON
    };
    let found = unsafe {
        SHGetFileInfoW(
            &HSTRING::from(path),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | size,
        )
    };
    (found != 0 && !info.hIcon.is_invalid()).then_some(info.hIcon)
}

/// The hotkey control paints a white field and ignores WM_CTLCOLOR*, so in
/// dark mode it is painted here: the same text, on the dark input color.
unsafe extern "system" fn hotkey_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if !DARK.with(Cell::get) || !matches!(msg, WM_PAINT | WM_ERASEBKGND | WM_NCPAINT) {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }
    if msg == WM_NCPAINT {
        // The border, in the gray of the dark edit boxes.
        unsafe {
            let hdc = GetWindowDC(Some(hwnd));
            let mut frame = RECT::default();
            let _ = GetWindowRect(hwnd, &mut frame);
            let frame = RECT {
                left: 0,
                top: 0,
                right: frame.right - frame.left,
                bottom: frame.bottom - frame.top,
            };
            let brush = CreateSolidBrush(COLORREF(DARK_INPUT_BORDER));
            FrameRect(hdc, &frame, brush);
            let _ = DeleteObject(brush.into());
            ReleaseDC(Some(hwnd), hdc);
        }
        return LRESULT(0);
    }
    let value = send(hwnd, HKM_GETHOTKEY, 0, 0) as u32;
    let (vk, flags) = (value & 0xff, (value >> 8) & 0xff);
    let modifiers = from_hotkeyf(flags);
    let text = if vk != 0 {
        hotkey::Hotkey { modifiers, vk }.to_string()
    } else if modifiers != 0 {
        // A modifier held without a key yet: "Ctrl+".
        let mut parts = hotkey::Hotkey {
            modifiers,
            vk: 0x41,
        }
        .to_string();
        parts.truncate(parts.len() - 1);
        parts
    } else {
        "None".to_string()
    };
    let font = HFONT(send(hwnd, WM_GETFONT, 0, 0) as _);
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut paint);
        SetBkMode(hdc, TRANSPARENT);
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let brush = CreateSolidBrush(COLORREF(DARK_INPUT));
        FillRect(hdc, &client, brush);
        let _ = DeleteObject(brush.into());
        client.left += 2;
        draw_text(hdc, client, &text, font, TEXT, false);
        if GetFocus() == hwnd {
            let x = client.left + text_width(hdc, &text, font);
            let mut caret = POINT::default();
            let _ = GetCaretPos(&mut caret);
            let _ = SetCaretPos(x, caret.y);
        }
        let _ = EndPaint(hwnd, &paint);
    }
    LRESULT(0)
}

/// Push buttons: GWLP_USERDATA is 1 while the mouse is over the button, so
/// it can be painted with its hover colors.
unsafe extern "system" fn button_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let hover = |on: bool| unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, isize::from(on));
        let _ = InvalidateRect(Some(hwnd), None, false);
    };
    match msg {
        WM_MOUSEMOVE if unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } == 0 => {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            if unsafe { TrackMouseEvent(&mut track) }.is_ok() {
                hover(true);
            }
        }
        WM_MOUSELEAVE => hover(false),
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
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

/// A validation problem, with the page that shows the offending field.
struct Invalid {
    page: Page,
    message: String,
}

fn invalid(page: Page, message: impl Into<String>) -> Invalid {
    Invalid {
        page,
        message: message.into(),
    }
}

/// Position of a peak on a -60..0 dB scale, 0.0 to 1.0.
fn level_position(peak: f32) -> f32 {
    if peak <= 0.001 {
        return 0.0;
    }
    ((20.0 * peak.log10() + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// The largest rectangle with the aspect ratio of `width` x `height`
/// centered in `area`.
fn fit(area: RECT, width: i32, height: i32) -> RECT {
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    if width <= 0 || height <= 0 || aw <= 0 || ah <= 0 {
        return area;
    }
    let (w, h) = if i64::from(aw) * i64::from(height) > i64::from(ah) * i64::from(width) {
        (
            (i64::from(ah) * i64::from(width) / i64::from(height)) as i32,
            ah,
        )
    } else {
        (
            aw,
            (i64::from(aw) * i64::from(height) / i64::from(width)) as i32,
        )
    };
    RECT {
        left: area.left + (aw - w) / 2,
        top: area.top + (ah - h) / 2,
        right: area.left + (aw - w) / 2 + w,
        bottom: area.top + (ah - h) / 2 + h,
    }
}

/// Copies a part of the screen (virtual desktop pixels) into `area`.
fn blit_screen(hdc: HDC, area: RECT, source: RECT) -> bool {
    let (sw, sh) = (source.right - source.left, source.bottom - source.top);
    if sw <= 0 || sh <= 0 {
        return false;
    }
    let dst = fit(area, sw, sh);
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return false;
        }
        SetStretchBltMode(hdc, HALFTONE);
        let _ = SetBrushOrgEx(hdc, 0, 0, None);
        let ok = StretchBlt(
            hdc,
            dst.left,
            dst.top,
            dst.right - dst.left,
            dst.bottom - dst.top,
            Some(screen),
            source.left,
            source.top,
            sw,
            sh,
            SRCCOPY,
        )
        .as_bool();
        ReleaseDC(None, screen);
        ok
    }
}

/// Draws the client area of another application's window into `area`,
/// even when it is covered by other windows.
fn print_window(hdc: HDC, area: RECT, window: HWND) -> bool {
    let mut client = RECT::default();
    if unsafe { GetClientRect(window, &mut client) }.is_err() {
        return false;
    }
    let (w, h) = (client.right, client.bottom);
    if w <= 0 || h <= 0 {
        return false;
    }
    let dst = fit(area, w, h);
    unsafe {
        let memory = CreateCompatibleDC(Some(hdc));
        let bitmap = CreateCompatibleBitmap(hdc, w, h);
        let old = SelectObject(memory, bitmap.into());
        let ok = PrintWindow(window, memory, PRINT_WINDOW_FLAGS(PW_CLIENT_FULL)).as_bool();
        if ok {
            SetStretchBltMode(hdc, HALFTONE);
            let _ = SetBrushOrgEx(hdc, 0, 0, None);
            let _ = StretchBlt(
                hdc,
                dst.left,
                dst.top,
                dst.right - dst.left,
                dst.bottom - dst.top,
                Some(memory),
                0,
                0,
                w,
                h,
                SRCCOPY,
            );
        }
        SelectObject(memory, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        ok
    }
}

impl Settings {
    /// Applies the theme chosen in the Theme box (light or dark) to the
    /// painted parts, the title bar and every control.
    fn apply_theme(&mut self) {
        let setting = theme::THEMES
            .get(Self::combo_index(self.c.theme))
            .map(|(id, _)| *id)
            .unwrap_or("system");
        let dark = theme::is_dark(setting);
        let changed = DARK.with(|d| d.replace(dark)) != dark;
        theme::set_app_mode(dark);
        theme::allow_dark(self.hwnd, dark);
        theme::title_bar(self.hwnd, dark);

        let mut child = unsafe { GetWindow(self.hwnd, GW_CHILD) }.ok();
        while let Some(control) = child.filter(|c| !c.is_invalid()) {
            self.theme_control(control, dark);
            child = unsafe { GetWindow(control, GW_HWNDNEXT) }.ok();
        }

        unsafe {
            let _ = DeleteObject(self.card_brush.into());
            self.card_brush = CreateSolidBrush(COLORREF(tone(CARD)));
        }
        if changed {
            // The glyph icons of the lists are drawn in the theme's color.
            self.fill_video_list();
            self.sync_checks();
            self.fill_source_list();
        }
        unsafe {
            let _ = RedrawWindow(
                Some(self.hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
            );
        }
    }

    fn theme_control(&self, control: HWND, dark: bool) {
        let mut name = [0u16; 64];
        let len = unsafe { GetClassNameW(control, &mut name) }.max(0) as usize;
        let class = String::from_utf16_lossy(&name[..len]).to_ascii_lowercase();
        let style = unsafe { GetWindowLongPtrW(control, GWL_STYLE) } as u32;
        theme::allow_dark(control, dark);
        let set = |name: PCWSTR| {
            let _ = unsafe { SetWindowTheme(control, name, PCWSTR::null()) };
        };
        match class.as_str() {
            "syslistview32" => {
                set(if dark {
                    w!("DarkMode_Explorer")
                } else {
                    w!("Explorer")
                });
                let back = tone(CARD) as isize;
                let text = tone(TEXT) as isize;
                send(control, LVM_SETBKCOLOR, 0, back);
                send(control, LVM_SETTEXTBKCOLOR, 0, back);
                send(control, LVM_SETTEXTCOLOR, 0, text);
            }
            // Owner-drawn toggles paint themselves.
            "button" if style & 0xf == BS_OWNERDRAW as u32 => {}
            "combobox" | "edit" if dark => set(w!("DarkMode_CFD")),
            _ if dark => set(w!("DarkMode_Explorer")),
            // Back to the default visual style.
            _ => unsafe {
                let _ = SetWindowTheme(control, PCWSTR::null(), PCWSTR::null());
            },
        }
    }

    fn show_page(&mut self, page: Page) {
        self.page = page;
        let mut first = None;
        for (p, control) in &self.page_controls {
            let visible = *p == page;
            unsafe {
                let _ = ShowWindow(*control, if visible { SW_SHOW } else { SW_HIDE });
            }
            if visible && first.is_none() {
                first = Some(*control);
            }
        }
        if page == Page::Capture {
            self.ticks = 0;
            self.refresh_live();
        }
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
        if let Some(control) = first {
            let _ = unsafe { SetFocus(Some(control)) };
        }
    }

    // Video source --------------------------------------------------------

    fn fill_video_list(&mut self) {
        send(self.c.video_list, LVM_DELETEALLITEMS, 0, 0);
        let size = unsafe { GetSystemMetrics(SM_CXICON) };
        let icons: Vec<HICON> = self
            .video_items
            .iter()
            .map(|item| match (&item.choice, &item.path) {
                (VideoChoice::Monitor(_), _) => {
                    icon::glyph(size, GLYPH_MONITOR, glyph_color(false))
                }
                (VideoChoice::App(_), Some(path)) => file_icon(path, false)
                    .unwrap_or_else(|| icon::glyph(size, GLYPH_APP, glyph_color(false))),
                (VideoChoice::App(_), None) => icon::glyph(size, GLYPH_APP, glyph_color(true)),
            })
            .collect();
        set_image_list(self.c.video_list, LVSIL_NORMAL, image_list(size, &icons));
        for (index, item) in self.video_items.iter().enumerate() {
            insert_item(self.c.video_list, index, &item.label, index as i32);
        }
        if self.video_selected < self.video_items.len() {
            let both = LVIS_SELECTED.0 | LVIS_FOCUSED.0;
            set_item_state(self.c.video_list, self.video_selected, both, both);
            send(self.c.video_list, LVM_ENSUREVISIBLE, self.video_selected, 0);
        }
    }

    /// Lists the running applications again (Refresh button).
    fn refresh_apps(&mut self) {
        self.sync_checks();
        self.apps = running_apps();
        let current = self
            .video_items
            .get(self.video_selected)
            .map(|i| i.choice.clone());
        self.video_items = video_items(&self.apps, &self.base, current.as_ref());
        self.video_selected = current
            .and_then(|c| index_of(&self.video_items, &c))
            .unwrap_or(0);
        self.recorded_item = None;
        self.fill_video_list();
        self.fill_source_list();
        self.preview_hwnd = None;
        self.preview_lookup = 0;
        self.refresh_live();
    }

    fn select_video(&mut self, index: usize) {
        if index >= self.video_items.len() || index == self.video_selected {
            return;
        }
        self.video_selected = index;
        self.preview_hwnd = None;
        self.preview_lookup = 0;
        self.refresh_live();
    }

    /// Clicking empty space clears the selection: select the source again.
    fn keep_video_selection(&self) {
        let selected = send(
            self.c.video_list,
            LVM_GETNEXTITEM,
            usize::MAX,
            LVNI_SELECTED as isize,
        );
        if selected < 0 && self.video_selected < self.video_items.len() {
            let both = LVIS_SELECTED.0 | LVIS_FOCUSED.0;
            set_item_state(self.c.video_list, self.video_selected, both, both);
        }
    }

    fn label_of(&self, choice: &VideoChoice) -> String {
        match index_of(&self.video_items, choice) {
            Some(i) => self.video_items[i].label.clone(),
            None => match choice {
                VideoChoice::App(exe) => exe_stem(exe),
                VideoChoice::Monitor(name) => name.trim_start_matches(r"\\.\").to_string(),
            },
        }
    }

    // Live state ----------------------------------------------------------

    fn on_timer(&mut self) {
        self.poll_update();
        let slow = self.ticks.is_multiple_of(SLOW_TICKS);
        self.ticks = self.ticks.wrapping_add(1);
        if self.page != Page::Capture {
            // Only the state pill of the sidebar is live on the other pages.
            if slow {
                let before = self.state_pill();
                self.read_status();
                if self.state_pill() != before {
                    let area = self.scaled(Self::state_pill_area());
                    let _ = unsafe { InvalidateRect(Some(self.hwnd), Some(&area), false) };
                }
            }
            return;
        }
        if slow {
            let before = self.state_pill();
            self.refresh_live();
            if self.state_pill() != before {
                let area = self.scaled(Self::state_pill_area());
                let _ = unsafe { InvalidateRect(Some(self.hwnd), Some(&area), false) };
            }
        }
        self.update_meters();
    }

    /// Reads the recording state from the engine.
    fn read_status(&mut self) {
        // None: the app state is busy; keep what we have.
        if let Some(status) = super::live_status() {
            self.status = status;
        }
        self.live = match &self.status {
            Some(status) => Live {
                known: true,
                recording: true,
                error: status.error(),
                target: status.target(),
                video_info: status.video_info(),
            },
            None => Live {
                known: true,
                ..Live::default()
            },
        };
    }

    /// Reads the recording state, finds the window to preview and repaints
    /// the preview card.
    fn refresh_live(&mut self) {
        self.read_status();
        self.meters = self.status.as_ref().map(|s| s.meters()).unwrap_or_default();

        let recorded = if self.live.recording && !self.live.target.monitor.is_empty() {
            let choice = match &self.live.target.window_exe {
                Some(exe) => VideoChoice::App(exe.clone()),
                None => VideoChoice::Monitor(self.live.target.monitor.clone()),
            };
            index_of(&self.video_items, &choice)
        } else {
            None
        };
        if recorded != self.recorded_item {
            self.recorded_item = recorded;
            let _ = unsafe { InvalidateRect(Some(self.c.video_list), None, false) };
        }

        match self.video_items.get(self.video_selected).map(|i| &i.choice) {
            Some(VideoChoice::App(exe)) => {
                let valid = self
                    .preview_hwnd
                    .is_some_and(|h| unsafe { IsWindow(Some(h)) }.as_bool());
                if !valid {
                    self.preview_hwnd = None;
                    if self.preview_lookup == 0 {
                        self.preview_hwnd = process::find_window(exe);
                        self.preview_lookup = 4;
                    } else {
                        self.preview_lookup -= 1;
                    }
                }
            }
            _ => self.preview_hwnd = None,
        }

        let card = self.scaled(rect(CONTENT_X, CONTENT_TOP, CONTENT_W, PREVIEW_CARD_H));
        let _ = unsafe { InvalidateRect(Some(self.hwnd), Some(&card), false) };
    }

    fn update_meters(&mut self) {
        self.views.resize(self.rows.len(), MeterView::Idle);
        for (index, row) in self.rows.iter().enumerate() {
            let meter = self
                .meters
                .iter()
                .find(|(kind, _)| row_matches(&row.kind, kind))
                .map(|(_, m)| m);
            let old = self.views[index];
            let view = match meter {
                None => MeterView::Idle,
                Some(meter) => {
                    let peak = meter.take_peak();
                    if meter.is_active() {
                        let previous = match old {
                            MeterView::Level(v) => v,
                            _ => 0.0,
                        };
                        MeterView::Level(peak.max(previous * 0.75))
                    } else {
                        MeterView::Unavailable
                    }
                }
            };
            let changed = match (old, view) {
                (MeterView::Level(a), MeterView::Level(b)) => {
                    (level_position(a) - level_position(b)).abs() > 0.004
                }
                (a, b) => a != b,
            };
            self.views[index] = view;
            if changed && let Some(r) = subitem_rect(self.c.sources, index, 1) {
                let _ = unsafe { InvalidateRect(Some(self.c.sources), Some(&r), false) };
            }
        }
    }

    // Audio sources ---------------------------------------------------------

    fn app_label(&self, exe: &str) -> String {
        if let Some(app) = self.apps.iter().find(|a| a.exe.eq_ignore_ascii_case(exe)) {
            return app.label.clone();
        }
        self.base
            .audio
            .applications
            .iter()
            .find(|a| a.exe.eq_ignore_ascii_case(exe))
            .map(ApplicationConfig::display_name)
            .unwrap_or_else(|| exe_stem(exe))
    }

    fn row_label(&self, row: &SourceRow) -> String {
        match &row.kind {
            RowKind::System => "System audio (everything you hear)".into(),
            RowKind::DefaultMicrophone => "Default microphone".into(),
            RowKind::Microphone {
                name, connected, ..
            } => {
                if *connected {
                    name.clone()
                } else {
                    format!("{name} (disconnected)")
                }
            }
            RowKind::Application(exe) => format!("{} ({exe})", self.app_label(exe)),
        }
    }

    fn fill_source_list(&mut self) {
        send(self.c.sources, LVM_DELETEALLITEMS, 0, 0);
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let gray = glyph_color(false);
        let mut icons = vec![
            icon::glyph(size, GLYPH_SPEAKER, gray),
            icon::glyph(size, GLYPH_MICROPHONE, gray),
            icon::glyph(size, GLYPH_APP, gray),
        ];
        let mut images = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let image = match &row.kind {
                RowKind::System => 0,
                RowKind::DefaultMicrophone | RowKind::Microphone { .. } => 1,
                RowKind::Application(exe) => {
                    let found = self
                        .apps
                        .iter()
                        .find(|a| a.exe.eq_ignore_ascii_case(exe))
                        .and_then(|a| file_icon(&a.path, true));
                    match found {
                        Some(icon) => {
                            icons.push(icon);
                            icons.len() as i32 - 1
                        }
                        None => 2,
                    }
                }
            };
            images.push(image);
        }
        set_image_list(self.c.sources, LVSIL_SMALL, image_list(size, &icons));

        for (index, row) in self.rows.iter().enumerate() {
            insert_item(self.c.sources, index, &self.row_label(row), images[index]);
            set_subitem_text(self.c.sources, index, 2, &format!("{}%", row.volume));
            set_item_state(
                self.c.sources,
                index,
                if row.checked { 2 << 12 } else { 1 << 12 },
                LVIS_STATEIMAGEMASK.0,
            );
        }
        self.views = vec![MeterView::Idle; self.rows.len()];
        let select = self
            .selected
            .unwrap_or(0)
            .min(self.rows.len().saturating_sub(1));
        if !self.rows.is_empty() {
            let both = LVIS_SELECTED.0 | LVIS_FOCUSED.0;
            set_item_state(self.c.sources, select, both, both);
            send(self.c.sources, LVM_ENSUREVISIBLE, select, 0);
        }
        self.select_row((!self.rows.is_empty()).then_some(select));
    }

    /// Copies the check boxes of the list into the rows.
    fn sync_checks(&mut self) {
        for (index, row) in self.rows.iter_mut().enumerate() {
            row.checked = is_checked(self.c.sources, index);
        }
    }

    fn select_row(&mut self, index: Option<usize>) {
        self.selected = index.filter(|&i| i < self.rows.len());
        unsafe {
            let _ = EnableWindow(self.c.volume, self.selected.is_some());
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
            if self.rows[i].volume != pos {
                self.rows[i].volume = pos;
                set_subitem_text(self.c.sources, i, 2, &format!("{pos}%"));
            }
            self.update_volume_label();
        }
    }

    /// Entries for the "Add application" menu: (label, exe), the recorded
    /// window's application first.
    fn app_menu_entries(&self) -> Vec<(String, String)> {
        let added = |exe: &str| {
            self.rows
                .iter()
                .any(|r| matches!(&r.kind, RowKind::Application(e) if e.eq_ignore_ascii_case(exe)))
        };
        let mut entries: Vec<(String, String)> = Vec::new();
        if let Some(VideoChoice::App(exe)) =
            self.video_items.get(self.video_selected).map(|i| &i.choice)
            && !added(exe)
        {
            entries.push((
                format!("{} (the recorded window)", self.app_label(exe)),
                exe.clone(),
            ));
        }
        for app in &self.apps {
            if !added(&app.exe)
                && !entries
                    .iter()
                    .any(|(_, e)| e.eq_ignore_ascii_case(&app.exe))
            {
                entries.push((format!("{} ({})", app.label, app.exe), app.exe.clone()));
            }
        }
        entries
    }

    fn add_application(&mut self, exe: String) -> Option<String> {
        self.sync_checks();
        let exists = self
            .rows
            .iter()
            .any(|r| matches!(&r.kind, RowKind::Application(e) if e.eq_ignore_ascii_case(&exe)));
        if exists {
            return Some(format!("{exe} is already in the list."));
        }
        self.rows.push(SourceRow {
            kind: RowKind::Application(exe),
            volume: 100,
            checked: true,
        });
        self.selected = Some(self.rows.len() - 1);
        self.fill_source_list();
        None
    }

    fn remove_application(&mut self) -> Option<String> {
        let Some(index) = self.selected else {
            return Some("Select an application in the list first.".into());
        };
        if !matches!(self.rows[index].kind, RowKind::Application(_)) {
            return Some(
                "Only applications can be removed. Uncheck a device to stop recording it.".into(),
            );
        }
        self.sync_checks();
        self.rows.remove(index);
        self.selected = Some(index.saturating_sub(1));
        self.fill_source_list();
        None
    }

    fn combo_index(combo: HWND) -> usize {
        send(combo, CB_GETCURSEL, 0, 0).max(0) as usize
    }

    /// Reads every control into a new configuration.
    fn collect(&mut self) -> std::result::Result<Config, Invalid> {
        let mut config = self.base.clone();

        let secs: u32 = util::window_text(self.c.buffer)
            .trim()
            .parse()
            .map_err(|_| {
                invalid(
                    Page::General,
                    "The replay length must be a number of seconds.",
                )
            })?;
        if !(config::MIN_BUFFER_SECS..=config::MAX_BUFFER_SECS).contains(&secs) {
            return Err(invalid(
                Page::General,
                format!(
                    "The replay length must be between {} and {} seconds.",
                    config::MIN_BUFFER_SECS,
                    config::MAX_BUFFER_SECS
                ),
            ));
        }
        config.buffer_seconds = secs;

        let raw = send(self.c.hotkey, HKM_GETHOTKEY, 0, 0) as u32;
        let vk = raw & 0xff;
        if vk == 0 {
            return Err(invalid(
                Page::General,
                "Choose a hotkey: click the hotkey field and press the key combination.",
            ));
        }
        let key = Hotkey {
            modifiers: from_hotkeyf((raw >> 8) & 0xff),
            vk,
        };
        config.hotkey = key.to_string();

        let output = util::window_text(self.c.output).trim().to_string();
        if output.is_empty() {
            return Err(invalid(Page::General, "Choose a folder for the clips."));
        }
        let output = PathBuf::from(output);
        std::fs::create_dir_all(&output).map_err(|e| {
            invalid(
                Page::General,
                format!(
                    "The clips folder cannot be created:\n{}\n{e}",
                    output.display()
                ),
            )
        })?;
        config.output_dir = output;
        config.start_with_windows = toggle_on(self.c.autostart);
        config.save_sound = toggle_on(self.c.save_sound);

        match self.video_items.get(self.video_selected) {
            Some(VideoItem {
                choice: VideoChoice::Monitor(name),
                primary,
                ..
            }) => {
                config.video.monitor = if *primary {
                    String::new()
                } else {
                    name.clone()
                };
                config.video.window_app.clear();
            }
            Some(VideoItem {
                choice: VideoChoice::App(exe),
                ..
            }) => config.video.window_app = exe.clone(),
            None => {
                return Err(invalid(
                    Page::Capture,
                    "Choose what to record in the video source list.",
                ));
            }
        }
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
            .map_err(|_| invalid(Page::Quality, "The video bitrate must be a number."))?;
        if !(1..=150).contains(&bitrate) {
            return Err(invalid(
                Page::Quality,
                "The video bitrate must be between 1 and 150 Mbps.",
            ));
        }
        config.video.bitrate_mbps = bitrate;
        config.video.capture_cursor = toggle_on(self.c.cursor);

        self.sync_checks();
        config.audio.system_audio = false;
        config.audio.microphones.clear();
        config.audio.applications.clear();
        for row in &self.rows {
            match &row.kind {
                RowKind::System => {
                    config.audio.system_audio = row.checked;
                    config.audio.system_volume = row.volume;
                }
                RowKind::DefaultMicrophone if row.checked => {
                    config.audio.microphones.push(MicrophoneConfig {
                        id: String::new(),
                        name: "Default microphone".into(),
                        volume: row.volume,
                    })
                }
                RowKind::Microphone { id, name, .. } if row.checked => {
                    config.audio.microphones.push(MicrophoneConfig {
                        id: id.clone(),
                        name: name.clone(),
                        volume: row.volume,
                    })
                }
                RowKind::Application(exe) if row.checked => {
                    let previous = self
                        .base
                        .audio
                        .applications
                        .iter()
                        .find(|a| a.exe.eq_ignore_ascii_case(exe));
                    config.audio.applications.push(ApplicationConfig {
                        exe: exe.clone(),
                        name: previous.map(|a| a.name.clone()).unwrap_or_default(),
                        volume: row.volume,
                    })
                }
                _ => {}
            }
        }
        config.audio.separate_tracks = toggle_on(self.c.separate);
        config.audio.bitrate_kbps = aac::SUPPORTED_BITRATES
            .get(Self::combo_index(self.c.audio_bitrate))
            .map(|b| b / 1000)
            .unwrap_or(160);
        config.check_updates = toggle_on(self.c.check_updates);
        config.theme = theme::THEMES
            .get(Self::combo_index(self.c.theme))
            .map(|(id, _)| id.to_string())
            .unwrap_or_else(|| "system".into());

        config.sanitize();
        Ok(config)
    }

    // Painting ----------------------------------------------------------

    fn nav_rect(&self, index: usize) -> RECT {
        rect(
            8,
            NAV_TOP + index as i32 * (NAV_H + 4),
            SIDEBAR_W - 16,
            NAV_H,
        )
    }

    fn nav_at(&self, x: i32, y: i32) -> Option<usize> {
        let (x, y) = (x * 96 / self.dpi as i32, y * 96 / self.dpi as i32);
        (0..PAGES.len()).find(|&i| {
            let r = self.nav_rect(i);
            x >= r.left && x < r.right && y >= r.top && y < r.bottom
        })
    }

    fn scaled(&self, r: RECT) -> RECT {
        RECT {
            left: scale(r.left, self.dpi),
            top: scale(r.top, self.dpi),
            right: scale(r.right, self.dpi),
            bottom: scale(r.bottom, self.dpi),
        }
    }

    fn paint(&self, hdc: HDC, client: RECT) {
        let d = |v: i32| scale(v, self.dpi);
        fill(hdc, client, BACKGROUND);

        // Sidebar and footer are panels, like the bars of Simple Matrix.
        fill(
            hdc,
            RECT {
                right: d(SIDEBAR_W),
                ..client
            },
            CARD,
        );
        fill(
            hdc,
            RECT {
                left: d(SIDEBAR_W),
                top: d(CLIENT_H - FOOTER_H),
                ..client
            },
            CARD,
        );

        // Brand: logo, name and version.
        unsafe {
            SetBkMode(hdc, TRANSPARENT);
            let _ = DrawIconEx(
                hdc,
                d(20),
                d(24),
                self.icons[2],
                d(LOGO),
                d(LOGO),
                0,
                None,
                DI_NORMAL,
            );
        }
        let name = self.scaled(rect(20 + LOGO + 10, 24, SIDEBAR_W - LOGO - 40, LOGO));
        draw_text(hdc, name, "Clipin", self.fonts.brand, TEXT, false);
        let version = RECT {
            left: name.left + text_width(hdc, "Clipin", self.fonts.brand) + d(6),
            top: name.top + d(2),
            ..name
        };
        draw_text(
            hdc,
            version,
            &format!("v{}", update::CURRENT_VERSION),
            self.fonts.small,
            TEXT_SECONDARY,
            false,
        );
        self.draw_state_pill(hdc);
        self.draw_update_box(hdc);

        for (i, (page, label, glyph)) in PAGES.iter().enumerate() {
            let r = self.scaled(self.nav_rect(i));
            let selected = *page == self.page;
            if selected || self.hover == Some(i) {
                let color = if selected { NAV_SELECTED } else { NAV_HOVER };
                round_rect(hdc, r, d(8), color, None);
            }
            let color = if selected { ACCENT_TEXT } else { TEXT };
            let icon = RECT {
                left: r.left + d(14),
                ..r
            };
            draw_text(hdc, icon, glyph, self.fonts.icon, color, false);
            let text = RECT {
                left: r.left + d(44),
                ..r
            };
            draw_text(hdc, text, label, self.fonts.body, color, false);
        }

        // Page cards and texts.
        for card in self.cards.iter().filter(|c| c.page == self.page) {
            round_rect(hdc, self.scaled(card.rect), d(10), CARD, Some(CARD_BORDER));
        }
        for t in self.texts.iter().filter(|t| t.page == self.page) {
            let r = self.scaled(t.rect);
            if t.wrap {
                draw_wrapped(hdc, r, &t.text, self.fonts.get(t.font), t.color);
            } else {
                draw_text(hdc, r, &t.text, self.fonts.get(t.font), t.color, false);
            }
        }
        if self.page == Page::Capture {
            self.paint_capture(hdc);
        }

        // Footer.
        let footer_top = d(CLIENT_H - FOOTER_H);
        draw_text(
            hdc,
            RECT {
                left: d(CONTENT_X),
                top: footer_top,
                right: d(CLIENT_W - 28 - 3 * (FOOTER_BUTTON_W + 8) - 16),
                bottom: client.bottom,
            },
            "Video and audio changes restart the recording.",
            self.fonts.small,
            TEXT_SECONDARY,
            false,
        );
    }

    /// Follows the update state: button, texts and progress bar.
    fn poll_update(&mut self) {
        let phase = update::phase();
        if phase == self.update_phase {
            return;
        }
        self.update_phase = phase;
        let label = match &self.update_phase {
            update::Phase::Available(version) => Some(format!("Update to {version}")),
            update::Phase::Failed { retry: true, .. } => Some("Try again".to_string()),
            _ => None,
        };
        unsafe {
            match label {
                Some(label) => {
                    let _ = SetWindowTextW(self.update_button, &HSTRING::from(label));
                    let _ = InvalidateRect(Some(self.update_button), None, false);
                    let _ = ShowWindow(self.update_button, SW_SHOW);
                }
                None => {
                    let _ = ShowWindow(self.update_button, SW_HIDE);
                }
            }
            let area = self.scaled(rect(
                0,
                update_box_top(true) - 2,
                SIDEBAR_W,
                UPDATE_BOX_BOTTOM - update_box_top(true) + 4,
            ));
            let _ = InvalidateRect(Some(self.hwnd), Some(&area), false);
        }
    }

    /// The update box of the sidebar: what is going on with updates, the
    /// download progress, and (as a control) the button to update.
    fn draw_update_box(&self, hdc: HDC) {
        use update::Phase;
        let (title, title_color, text, progress, full) = match &self.update_phase {
            Phase::Idle => return,
            Phase::Checking => (
                "Updates".to_string(),
                TEXT,
                "Checking for updates...".to_string(),
                None,
                false,
            ),
            Phase::UpToDate => (
                "Up to date".to_string(),
                TEXT,
                format!("Version {} is the latest.", update::CURRENT_VERSION),
                None,
                false,
            ),
            Phase::Updated(version) => (
                "Updated".to_string(),
                ACCENT_TEXT,
                format!("Clipin was updated to version {version}."),
                None,
                false,
            ),
            Phase::Available(version) => (
                "Update available".to_string(),
                ACCENT_TEXT,
                format!("Version {version} is ready to install."),
                None,
                true,
            ),
            Phase::Downloading {
                version,
                received,
                total,
            } => {
                let mb = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
                let (text, fraction) = match total {
                    Some(total) if *total > 0 => {
                        let fraction = (*received as f64 / *total as f64).clamp(0.0, 1.0);
                        (
                            format!(
                                "Downloading... {:.0}% ({:.1} of {:.1} MB)",
                                fraction * 100.0,
                                mb(*received),
                                mb(*total)
                            ),
                            fraction,
                        )
                    }
                    _ => (format!("Downloading... {:.1} MB", mb(*received)), 0.0),
                };
                (
                    format!("Updating to {version}"),
                    ACCENT_TEXT,
                    text,
                    Some(fraction),
                    true,
                )
            }
            Phase::Restarting(version) => (
                format!("Updating to {version}"),
                ACCENT_TEXT,
                "Installed. Restarting Clipin...".to_string(),
                Some(1.0),
                true,
            ),
            Phase::Failed { message, retry } => (
                if *retry {
                    "Update failed"
                } else {
                    "Could not check"
                }
                .to_string(),
                WARNING,
                message.clone(),
                None,
                true,
            ),
        };

        let d = |v: i32| scale(v, self.dpi);
        let top = update_box_top(full);
        let area = self.scaled(rect(
            UPDATE_BOX_X,
            top,
            UPDATE_BOX_W,
            UPDATE_BOX_BOTTOM - top,
        ));
        round_rect(hdc, area, d(10), BACKGROUND, Some(CARD_BORDER));
        let inner =
            |dy: i32, h: i32| self.scaled(rect(UPDATE_BOX_X + 12, top + dy, UPDATE_BOX_W - 24, h));
        draw_text(
            hdc,
            inner(10, 22),
            &title,
            self.fonts.section,
            title_color,
            false,
        );
        // Room for the text: down to the button or the progress bar.
        let button_shown = matches!(
            self.update_phase,
            Phase::Available(_) | Phase::Failed { retry: true, .. }
        );
        let text_h = if button_shown || progress.is_some() {
            36
        } else if full {
            72
        } else {
            30
        };
        draw_wrapped(
            hdc,
            inner(34, text_h),
            &text,
            self.fonts.small,
            TEXT_SECONDARY,
        );
        if let Some(fraction) = progress {
            let track = inner(84, 8);
            round_rect(hdc, track, d(8), METER_TRACK, None);
            let width = ((track.right - track.left) as f64 * fraction).round() as i32;
            if width > 0 {
                let bar = RECT {
                    right: track.left + width.max(d(8)),
                    ..track
                };
                round_rect(hdc, bar, d(8), ACCENT, None);
            }
        }
    }

    /// Text, text color and background of the recording-state pill.
    fn state_pill(&self) -> Option<(&'static str, u32, u32)> {
        let live = &self.live;
        if !live.known {
            None
        } else if !live.recording {
            Some(("Not recording", TEXT_SECONDARY, ROW))
        } else if live.error.is_some() {
            Some(("Recording, with a problem", WARNING, WARNING_BG))
        } else {
            Some(("Recording", DANGER, DANGER_BG))
        }
    }

    /// The area of the state pill (96-DPI pixels), wide enough for any text.
    fn state_pill_area() -> RECT {
        rect(16, 64, SIDEBAR_W - 32, 26)
    }

    fn draw_state_pill(&self, hdc: HDC) {
        let Some((text, color, background)) = self.state_pill() else {
            return;
        };
        let d = |v: i32| scale(v, self.dpi);
        let area = self.scaled(Self::state_pill_area());
        let width = (d(30) + text_width(hdc, text, self.fonts.pill)).min(area.right - area.left);
        let pill = RECT {
            right: area.left + width,
            ..area
        };
        round_rect(hdc, pill, pill.bottom - pill.top, background, None);
        let cy = (pill.top + pill.bottom) / 2;
        let dot = RECT {
            left: pill.left + d(11),
            top: cy - d(4),
            right: pill.left + d(19),
            bottom: cy + d(4),
        };
        ellipse(hdc, dot, color);
        let label = RECT {
            left: dot.right + d(6),
            ..pill
        };
        draw_text(hdc, label, text, self.fonts.pill, color, false);
    }

    /// The preview and the recording state, on the first card.
    fn paint_capture(&self, hdc: HDC) {
        let area = self.scaled(rect(PREVIEW_X, PREVIEW_Y, PREVIEW_W, PREVIEW_H));
        self.draw_preview(hdc, area);

        let at = |dy: i32, h: i32| self.scaled(rect(STATUS_X, CONTENT_TOP + dy, STATUS_W, h));
        let live = &self.live;
        let (caption, dot, name) = if !live.known {
            ("", IDLE_DOT, "Checking...".to_string())
        } else if !live.recording {
            (
                "NOT RECORDING",
                IDLE_DOT,
                "Recording is stopped".to_string(),
            )
        } else {
            let name = match &live.target.window_exe {
                Some(exe) => self.label_of(&VideoChoice::App(exe.clone())),
                None if live.target.monitor.is_empty() => "Starting...".to_string(),
                None => self.label_of(&VideoChoice::Monitor(live.target.monitor.clone())),
            };
            let dot = if live.error.is_some() {
                WARNING
            } else {
                RECORDING
            };
            ("RECORDING NOW", dot, name)
        };
        unsafe { SetBkMode(hdc, TRANSPARENT) };
        draw_text(
            hdc,
            at(14, 16),
            caption,
            self.fonts.small,
            TEXT_SECONDARY,
            false,
        );
        let dot_rect = self.scaled(rect(STATUS_X, CONTENT_TOP + 41, 10, 10));
        ellipse(hdc, dot_rect, dot);
        let name_rect = self.scaled(rect(STATUS_X + 18, CONTENT_TOP + 32, STATUS_W - 18, 28));
        draw_text(hdc, name_rect, &name, self.fonts.heading, TEXT, false);

        let detail = match &live.error {
            Some(error) => error.clone(),
            None => live.video_info.clone(),
        };
        draw_wrapped(hdc, at(62, 34), &detail, self.fonts.small, TEXT_SECONDARY);
        if let Some(exe) = &live.target.waiting_for {
            let monitor = self.label_of(&VideoChoice::Monitor(live.target.monitor.clone()));
            let text = format!(
                "{} has no window open: {monitor} is recorded until it opens one.",
                self.app_label(exe)
            );
            draw_wrapped(hdc, at(96, 34), &text, self.fonts.small, TEXT_SECONDARY);
        }
        if live.recording {
            let audio = match self.meters.len() {
                0 => "Audio: off".to_string(),
                1 => "Audio: 1 source".to_string(),
                n => format!("Audio: {n} sources"),
            };
            draw_text(
                hdc,
                at(132, 18),
                &audio,
                self.fonts.small,
                TEXT_SECONDARY,
                false,
            );
        }

        let saved = choice_from_config(&self.base, &self.video_items);
        if let Some(item) = self.video_items.get(self.video_selected)
            && item.choice != saved
        {
            let text = format!("Selected: {}. Press Apply to record it.", item.label);
            draw_wrapped(hdc, at(152, 32), &text, self.fonts.small, ACCENT);
        }
    }

    fn draw_preview(&self, hdc: HDC, area: RECT) {
        let d = |v: i32| scale(v, self.dpi);
        round_rect(hdc, area, d(6), PREVIEW_BG, None);
        let Some(item) = self.video_items.get(self.video_selected) else {
            return;
        };
        let message = match &item.choice {
            VideoChoice::Monitor(_) => {
                (!blit_screen(hdc, area, item.screen)).then_some("Preview unavailable")
            }
            VideoChoice::App(_) => match self.preview_hwnd {
                None => Some("Not running. Its window appears here when it opens."),
                Some(h) if unsafe { IsIconic(h) }.as_bool() => {
                    Some("Minimized. Restore the window to see it.")
                }
                Some(h) if unsafe { IsHungAppWindow(h) }.as_bool() => Some("Not responding"),
                Some(h) => (!print_window(hdc, area, h)).then_some("Preview unavailable"),
            },
        };
        unsafe { SetBkMode(hdc, TRANSPARENT) };
        if let Some(text) = message {
            let mid = (area.top + area.bottom) / 2;
            let r = RECT {
                left: area.left + d(16),
                top: mid - d(18),
                right: area.right - d(16),
                bottom: mid + d(18),
            };
            draw_centered(hdc, r, text, self.fonts.small, PREVIEW_TEXT);
        }
        // Name tag in the top-left corner.
        let label = format!("Preview: {}", item.label);
        let tag = RECT {
            left: area.left + d(6),
            top: area.top + d(6),
            right: area.right - d(6),
            bottom: area.top + d(26),
        };
        let width = text_width(hdc, &label, self.fonts.small) + d(16);
        let pill = RECT {
            right: (tag.left + width).min(tag.right),
            ..tag
        };
        round_rect(hdc, pill, d(10), PREVIEW_BG, None);
        let text = RECT {
            left: pill.left + d(8),
            right: pill.right - d(8),
            ..pill
        };
        draw_text(hdc, text, &label, self.fonts.small, PREVIEW_TEXT, false);
    }

    fn draw_toggle(&self, item: &DRAWITEMSTRUCT) {
        let hdc = item.hDC;
        let d = |v: i32| scale(v, self.dpi);
        let on = toggle_on(item.hwndItem);
        fill(hdc, item.rcItem, CARD);
        let r = item.rcItem;
        let height = r.bottom - r.top;
        let pill = RECT {
            left: r.right - d(TOGGLE_W),
            top: r.top + (height - d(TOGGLE_H)) / 2,
            right: r.right,
            bottom: r.top + (height - d(TOGGLE_H)) / 2 + d(TOGGLE_H),
        };
        let radius = pill.bottom - pill.top;
        if on {
            round_rect(hdc, pill, radius, ACCENT, None);
        } else {
            round_rect(hdc, pill, radius, CARD, Some(TOGGLE_OFF_BORDER));
        }
        let knob = d(if on { 12 } else { 10 });
        let cy = (pill.top + pill.bottom) / 2;
        let cx = if on {
            pill.right - d(5) - knob / 2
        } else {
            pill.left + d(5) + knob / 2
        };
        let knob_rect = RECT {
            left: cx - knob / 2,
            top: cy - knob / 2,
            right: cx - knob / 2 + knob,
            bottom: cy - knob / 2 + knob,
        };
        ellipse(hdc, knob_rect, if on { CARD } else { TOGGLE_OFF_KNOB });
        unsafe { SetBkMode(hdc, TRANSPARENT) };
        let label = RECT {
            left: r.left,
            right: pill.left - d(10),
            ..r
        };
        draw_text(
            hdc,
            label,
            if on { "On" } else { "Off" },
            self.fonts.body,
            TEXT,
            true,
        );
        if item.itemState.0 & ODS_FOCUS.0 != 0 {
            let focus = RECT {
                left: pill.left - d(3),
                top: pill.top - d(3),
                right: pill.right + d(3),
                bottom: pill.bottom + d(3),
            };
            unsafe {
                let _ = DrawFocusRect(hdc, &focus);
            }
        }
    }

    /// A rounded push button; Save is the primary one, in the accent color.
    fn draw_button(&self, item: &DRAWITEMSTRUCT) {
        let hdc = item.hDC;
        let d = |v: i32| scale(v, self.dpi);
        let r = item.rcItem;
        fill(hdc, r, self.color_behind(item.hwndItem));

        let state = item.itemState.0;
        let pressed = state & ODS_SELECTED.0 != 0;
        let disabled = state & ODS_DISABLED.0 != 0;
        let focus = state & ODS_FOCUS.0 != 0 && state & ODS_NOFOCUSRECT.0 == 0;
        let hover = unsafe { GetWindowLongPtrW(item.hwndItem, GWLP_USERDATA) } != 0;
        let id = item.CtlID as i32;
        let primary = id == IDOK.0 || id == ID_UPDATE;
        let (background, border, text) = if disabled {
            (ROW, CARD_BORDER, TEXT_SECONDARY)
        } else if primary {
            let fill = if pressed { ACCENT_TEXT } else { ACCENT };
            (fill, fill, ON_ACCENT)
        } else if pressed {
            (BUTTON_PRESSED, ACCENT, TEXT)
        } else if hover {
            (NAV_HOVER, BUTTON_HOVER_BORDER, TEXT)
        } else {
            (ROW, CARD_BORDER, TEXT)
        };
        let border = if focus && !primary { ACCENT } else { border };
        round_rect(hdc, r, d(8), background, Some(border));
        if focus && primary {
            let inner = RECT {
                left: r.left + d(2),
                top: r.top + d(2),
                right: r.right - d(2),
                bottom: r.bottom - d(2),
            };
            round_rect(hdc, inner, d(6), background, Some(ON_ACCENT));
        }

        let label = util::window_text(item.hwndItem);
        unsafe { SetBkMode(hdc, TRANSPARENT) };
        draw_label(hdc, r, &label, self.fonts.body, text);
    }

    /// The color under a control: its card, the footer panel or the page.
    fn color_behind(&self, control: HWND) -> u32 {
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(control, &mut r);
        }
        let mut center = POINT {
            x: (r.left + r.right) / 2,
            y: (r.top + r.bottom) / 2,
        };
        let _ = unsafe { ScreenToClient(self.hwnd, &mut center) };
        if center.x < scale(SIDEBAR_W, self.dpi) {
            // The update box of the sidebar.
            return BACKGROUND;
        }
        if center.y >= scale(CLIENT_H - FOOTER_H, self.dpi) {
            return CARD;
        }
        let on_card = self.cards.iter().filter(|c| c.page == self.page).any(|c| {
            let r = self.scaled(c.rect);
            (r.left..r.right).contains(&center.x) && (r.top..r.bottom).contains(&center.y)
        });
        if on_card { CARD } else { BACKGROUND }
    }

    /// NM_CUSTOMDRAW of the two lists: the recording badge on the video
    /// tile being captured and the level meters of the audio sources.
    fn custom_draw(&self, draw: &mut NMLVCUSTOMDRAW) -> isize {
        let stage = draw.nmcd.dwDrawStage.0;
        let list = draw.nmcd.hdr.hwndFrom;
        if list == self.c.video_list {
            return match stage {
                CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW,
                CDDS_ITEMPREPAINT => {
                    self.list_selection(list, draw);
                    CDRF_NOTIFYPOSTPAINT | CDRF_NEWFONT
                }
                CDDS_ITEMPOSTPAINT => {
                    if self.recorded_item == Some(draw.nmcd.dwItemSpec) {
                        self.draw_badge(draw.nmcd.hdc, draw.nmcd.dwItemSpec);
                    }
                    CDRF_DODEFAULT
                }
                _ => CDRF_DODEFAULT,
            };
        }
        if list == self.c.sources {
            return match stage {
                CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW,
                CDDS_ITEMPREPAINT => {
                    self.list_selection(list, draw);
                    CDRF_NOTIFYSUBITEMDRAW | CDRF_NEWFONT
                }
                s if s == CDDS_ITEMPREPAINT | CDDS_SUBITEM => {
                    self.list_selection(list, draw);
                    if draw.iSubItem == 1 {
                        CDRF_NOTIFYPOSTPAINT | CDRF_NEWFONT
                    } else {
                        CDRF_NEWFONT
                    }
                }
                s if s == CDDS_ITEMPOSTPAINT | CDDS_SUBITEM => {
                    if draw.iSubItem == 1 {
                        self.draw_meter(draw.nmcd.hdc, draw.nmcd.dwItemSpec);
                    }
                    CDRF_DODEFAULT
                }
                _ => CDRF_DODEFAULT,
            };
        }
        CDRF_DODEFAULT
    }

    /// Paints the selected item of a list in the soft accent color, focused
    /// or not. (By default an unfocused list uses a system color: white in
    /// the gallery, unreadable under the white text of the dark theme.)
    fn list_selection(&self, list: HWND, draw: &mut NMLVCUSTOMDRAW) {
        let state = send(
            list,
            LVM_GETITEMSTATE,
            draw.nmcd.dwItemSpec,
            LVIS_SELECTED.0 as isize,
        );
        let selected = state as u32 & LVIS_SELECTED.0 != 0;
        draw.nmcd.uItemState &= !(CDIS_SELECTED | CDIS_FOCUS);
        draw.clrText = COLORREF(tone(TEXT));
        draw.clrTextBk = COLORREF(tone(if selected { NAV_SELECTED } else { CARD }));
        if selected && list == self.c.video_list && draw.nmcd.dwDrawStage.0 == CDDS_ITEMPREPAINT {
            // The whole tile, behind the icon and the label.
            let mut tile = RECT {
                left: LVIR_BOUNDS as i32,
                ..Default::default()
            };
            if send(
                list,
                LVM_GETITEMRECT,
                draw.nmcd.dwItemSpec,
                &mut tile as *mut _ as isize,
            ) != 0
            {
                round_rect(draw.nmcd.hdc, tile, scale(6, self.dpi), NAV_SELECTED, None);
            }
        }
    }

    /// A red dot on the icon of the tile being recorded.
    fn draw_badge(&self, hdc: HDC, index: usize) {
        let d = |v: i32| scale(v, self.dpi);
        let mut r = RECT {
            left: LVIR_ICON as i32,
            ..Default::default()
        };
        if send(
            self.c.video_list,
            LVM_GETITEMRECT,
            index,
            &mut r as *mut _ as isize,
        ) == 0
        {
            return;
        }
        let icon = unsafe { GetSystemMetrics(SM_CXICON) };
        let cx = (r.left + r.right) / 2 + icon / 2;
        let top = r.top + d(2);
        let size = d(14);
        let ring = RECT {
            left: cx - size / 2 - d(2),
            top: top - d(2),
            right: cx + size / 2 + d(2),
            bottom: top + size + d(2),
        };
        ellipse(hdc, ring, CARD);
        let dot = RECT {
            left: cx - size / 2,
            top,
            right: cx + size / 2,
            bottom: top + size,
        };
        ellipse(hdc, dot, RECORDING);
    }

    fn draw_meter(&self, hdc: HDC, index: usize) {
        let d = |v: i32| scale(v, self.dpi);
        let Some(r) = subitem_rect(self.c.sources, index, 1) else {
            return;
        };
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let view = self.views.get(index).copied().unwrap_or(MeterView::Idle);
        let text_rect = RECT {
            left: r.left + d(6),
            right: r.right - d(6),
            ..r
        };
        unsafe { SetBkMode(hdc, TRANSPARENT) };
        match view {
            MeterView::Level(peak) => {
                let mid = (r.top + r.bottom) / 2;
                let bar = RECT {
                    left: r.left + d(6),
                    top: mid - d(3),
                    right: r.right - d(10),
                    bottom: mid + d(3),
                };
                round_rect(hdc, bar, d(6), METER_TRACK, None);
                let position = level_position(peak);
                let width = ((bar.right - bar.left) as f32 * position) as i32;
                if width >= d(2) {
                    let color = if peak >= 0.89 {
                        METER_CLIP
                    } else if peak >= 0.5 {
                        METER_HIGH
                    } else {
                        METER_LOW
                    };
                    let filled = RECT {
                        right: bar.left + width,
                        ..bar
                    };
                    round_rect(hdc, filled, d(6), color, None);
                }
            }
            MeterView::Unavailable => {
                let text = match row.kind {
                    RowKind::Application(_) => "Not running",
                    _ => "Unavailable",
                };
                draw_text(
                    hdc,
                    text_rect,
                    text,
                    self.fonts.small,
                    TEXT_SECONDARY,
                    false,
                );
            }
            MeterView::Idle => {
                if is_checked(self.c.sources, index) {
                    draw_text(
                        hdc,
                        text_rect,
                        "Starts when applied",
                        self.fonts.small,
                        TEXT_SECONDARY,
                        false,
                    );
                }
            }
        }
    }
}

pub(super) fn fill(hdc: HDC, r: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(tone(color)));
        FillRect(hdc, &r, brush);
        let _ = DeleteObject(brush.into());
    }
}

pub(super) fn round_rect(hdc: HDC, r: RECT, radius: i32, color: u32, border: Option<u32>) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(tone(color)));
        let pen: HGDIOBJ = match border {
            Some(border) => CreatePen(PS_SOLID, 1, COLORREF(tone(border))).into(),
            None => GetStockObject(NULL_PEN),
        };
        let old_brush = SelectObject(hdc, brush.into());
        let old_pen = SelectObject(hdc, pen);
        // Without a pen, GDI shapes are one pixel short on the right/bottom.
        let extra = i32::from(border.is_none());
        let _ = RoundRect(
            hdc,
            r.left,
            r.top,
            r.right + extra,
            r.bottom + extra,
            radius,
            radius,
        );
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(brush.into());
        if border.is_some() {
            let _ = DeleteObject(pen);
        }
    }
}

pub(super) fn ellipse(hdc: HDC, r: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(tone(color)));
        let old_brush = SelectObject(hdc, brush.into());
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        let _ = Ellipse(hdc, r.left, r.top, r.right + 1, r.bottom + 1);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(brush.into());
    }
}

/// The UTF-16 text to hand to DrawTextW, or None for an empty string:
/// DrawTextW reads past an empty buffer (an access violation), so empty
/// text is never drawn.
fn text_units(text: &str) -> Option<Vec<u16>> {
    let units: Vec<u16> = text.encode_utf16().collect();
    (!units.is_empty()).then_some(units)
}

pub(super) fn draw_text(hdc: HDC, mut r: RECT, text: &str, font: HFONT, color: u32, right: bool) {
    let Some(mut wide) = text_units(text) else {
        return;
    };
    unsafe {
        let old = SelectObject(hdc, font.into());
        SetTextColor(hdc, COLORREF(tone(color)));
        let align = if right { DT_RIGHT } else { DT_LEFT };
        DrawTextW(
            hdc,
            &mut wide,
            &mut r,
            align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        SelectObject(hdc, old);
    }
}

/// One line, centered both ways (button labels).
pub(super) fn draw_label(hdc: HDC, mut r: RECT, text: &str, font: HFONT, color: u32) {
    let Some(mut wide) = text_units(text) else {
        return;
    };
    unsafe {
        let old = SelectObject(hdc, font.into());
        SetTextColor(hdc, COLORREF(tone(color)));
        DrawTextW(
            hdc,
            &mut wide,
            &mut r,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        SelectObject(hdc, old);
    }
}

fn draw_wrapped(hdc: HDC, mut r: RECT, text: &str, font: HFONT, color: u32) {
    let Some(mut wide) = text_units(text) else {
        return;
    };
    unsafe {
        let old = SelectObject(hdc, font.into());
        SetTextColor(hdc, COLORREF(tone(color)));
        DrawTextW(
            hdc,
            &mut wide,
            &mut r,
            DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        SelectObject(hdc, old);
    }
}

fn draw_centered(hdc: HDC, mut r: RECT, text: &str, font: HFONT, color: u32) {
    let Some(mut wide) = text_units(text) else {
        return;
    };
    unsafe {
        let old = SelectObject(hdc, font.into());
        SetTextColor(hdc, COLORREF(tone(color)));
        DrawTextW(
            hdc,
            &mut wide,
            &mut r,
            DT_CENTER | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        SelectObject(hdc, old);
    }
}

pub(super) fn text_width(hdc: HDC, text: &str, font: HFONT) -> i32 {
    let Some(mut wide) = text_units(text) else {
        return 0;
    };
    let mut r = RECT::default();
    unsafe {
        let old = SelectObject(hdc, font.into());
        DrawTextW(
            hdc,
            &mut wide,
            &mut r,
            DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
        );
        SelectObject(hdc, old);
    }
    r.right - r.left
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

/// Shows the "Add application" menu under `anchor`; returns the chosen exe.
fn pick_application(owner: HWND, anchor: HWND, entries: &[(String, String)]) -> Option<String> {
    let menu = unsafe { CreatePopupMenu() }.ok()?;
    unsafe {
        if entries.is_empty() {
            let _ = AppendMenuW(
                menu,
                MF_STRING | MF_DISABLED | MF_GRAYED,
                0,
                w!("No other application has a window open"),
            );
        }
        for (index, (label, _)) in entries.iter().enumerate() {
            let _ = AppendMenuW(menu, MF_STRING, index + 1, &HSTRING::from(label.as_str()));
            if index == 0 && label.ends_with("(the recorded window)") && entries.len() > 1 {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
        }
    }
    let mut button = RECT::default();
    let _ = unsafe { GetWindowRect(anchor, &mut button) };
    let command = unsafe {
        TrackPopupMenu(
            menu,
            TPM_RETURNCMD,
            button.left,
            button.bottom,
            None,
            owner,
            None,
        )
    }
    .0 as usize;
    let _ = unsafe { DestroyMenu(menu) };
    command
        .checked_sub(1)
        .and_then(|i| entries.get(i))
        .map(|(_, exe)| exe.clone())
}

fn open_url(url: &str) {
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(url),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

enum Action {
    None,
    Close,
    Browse(HWND, String),
    AddApp(HWND, Vec<(String, String)>),
    Message(String),
    Invalid(Page, String),
}

unsafe extern "system" fn settings_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let action = match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut client = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut client) };
            // Double-buffered to avoid flicker when switching pages.
            unsafe {
                let memory = CreateCompatibleDC(Some(hdc));
                let bitmap = CreateCompatibleBitmap(hdc, client.right, client.bottom);
                let old = SelectObject(memory, bitmap.into());
                if with_state(|s| s.paint(memory, client)).is_none() {
                    fill(memory, client, BACKGROUND);
                }
                let _ = BitBlt(
                    hdc,
                    0,
                    0,
                    client.right,
                    client.bottom,
                    Some(memory),
                    0,
                    0,
                    SRCCOPY,
                );
                SelectObject(memory, old);
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(memory);
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == TIMER_ID => {
            with_state(|s| s.on_timer());
            return LRESULT(0);
        }
        WM_DRAWITEM => {
            let item = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
            let toggle = item.CtlID as i32 >= ID_TOGGLE_BASE;
            let drawn = with_state(|s| {
                if toggle {
                    s.draw_toggle(item)
                } else {
                    s.draw_button(item)
                }
            });
            if drawn.is_some() {
                return LRESULT(1);
            }
            Action::None
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            // Controls sit on white cards.
            let hdc = HDC(wparam.0 as _);
            if let Some(brush) = with_state(|s| s.card_brush) {
                unsafe {
                    SetBkColor(hdc, COLORREF(tone(CARD)));
                    SetTextColor(hdc, COLORREF(tone(TEXT)));
                }
                return LRESULT(brush.0 as isize);
            }
            Action::None
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX if DARK.with(Cell::get) => {
            let hdc = HDC(wparam.0 as _);
            if let Some(brush) = with_state(|s| s.input_brush) {
                unsafe {
                    SetBkColor(hdc, COLORREF(DARK_INPUT));
                    SetTextColor(hdc, COLORREF(tone(TEXT)));
                }
                return LRESULT(brush.0 as isize);
            }
            Action::None
        }
        WM_SETTINGCHANGE => {
            // The Windows app mode changed: follow it if the theme is "system".
            if lparam.0 != 0 {
                let area =
                    unsafe { PCWSTR(lparam.0 as *const u16).to_string() }.unwrap_or_default();
                if area == "ImmersiveColorSet" {
                    with_state(|s| s.apply_theme());
                }
            }
            Action::None
        }
        WM_MOUSEMOVE => {
            let (x, y) = (
                (lparam.0 & 0xffff) as i16 as i32,
                ((lparam.0 >> 16) & 0xffff) as i16 as i32,
            );
            with_state(|s| {
                if !s.tracking_mouse {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    s.tracking_mouse = unsafe { TrackMouseEvent(&mut track) }.is_ok();
                }
                let hover = s.nav_at(x, y);
                if hover != s.hover {
                    s.hover = hover;
                    let sidebar = s.scaled(rect(0, 0, SIDEBAR_W, CLIENT_H));
                    let _ = unsafe { InvalidateRect(Some(hwnd), Some(&sidebar), false) };
                }
            });
            Action::None
        }
        WM_MOUSELEAVE => {
            with_state(|s| {
                s.tracking_mouse = false;
                if s.hover.take().is_some() {
                    let sidebar = s.scaled(rect(0, 0, SIDEBAR_W, CLIENT_H));
                    let _ = unsafe { InvalidateRect(Some(hwnd), Some(&sidebar), false) };
                }
            });
            Action::None
        }
        WM_SETCURSOR => {
            let mut point = POINT::default();
            let over_nav = unsafe { GetCursorPos(&mut point) }.is_ok()
                && unsafe { ScreenToClient(hwnd, &mut point) }.as_bool()
                && wparam.0 == hwnd.0 as usize
                && with_state(|s| s.nav_at(point.x, point.y).is_some()).unwrap_or(false);
            if over_nav && let Ok(hand) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe { SetCursor(Some(hand)) };
                return LRESULT(1);
            }
            Action::None
        }
        WM_LBUTTONDOWN => {
            let (x, y) = (
                (lparam.0 & 0xffff) as i16 as i32,
                ((lparam.0 >> 16) & 0xffff) as i16 as i32,
            );
            with_state(|s| {
                if let Some(i) = s.nav_at(x, y) {
                    s.show_page(PAGES[i].0);
                }
            });
            Action::None
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            let code = ((wparam.0 >> 16) & 0xffff) as u32;
            if id == IDOK.0 {
                with_state(|s| match s.collect() {
                    Ok(config) => {
                        RESULT.with(|cell| *cell.borrow_mut() = Some(config));
                        s.saved = true;
                        Action::Close
                    }
                    Err(e) => Action::Invalid(e.page, e.message),
                })
                .unwrap_or(Action::None)
            } else if id == ID_APPLY {
                with_state(|s| match s.collect() {
                    Ok(config) => {
                        RESULT.with(|cell| *cell.borrow_mut() = Some(config.clone()));
                        s.base = config;
                        let _ = unsafe {
                            PostMessageW(Some(s.owner), WM_APP_SETTINGS_APPLY, WPARAM(0), LPARAM(0))
                        };
                        let _ = unsafe { InvalidateRect(Some(s.hwnd), None, false) };
                        Action::None
                    }
                    Err(e) => Action::Invalid(e.page, e.message),
                })
                .unwrap_or(Action::None)
            } else if id == IDCANCEL.0 {
                Action::Close
            } else if id == ID_BROWSE {
                with_state(|s| Action::Browse(s.c.output, util::window_text(s.c.output)))
                    .unwrap_or(Action::None)
            } else if code == CBN_SELCHANGE
                && with_state(|s| s.c.theme.0 as isize == lparam.0).unwrap_or(false)
            {
                // Preview the theme right away.
                with_state(|s| s.apply_theme());
                Action::None
            } else if id == ID_REFRESH {
                with_state(|s| s.refresh_apps());
                Action::None
            } else if id == ID_ADD_APP {
                with_state(|s| Action::AddApp(s.c.add_app, s.app_menu_entries()))
                    .unwrap_or(Action::None)
            } else if id == ID_REMOVE_APP {
                with_state(|s| s.remove_application())
                    .flatten()
                    .map(Action::Message)
                    .unwrap_or(Action::None)
            } else if id == ID_UPDATE {
                if let Some(owner) = with_state(|s| s.owner) {
                    let _ = unsafe {
                        PostMessageW(Some(owner), WM_APP_INSTALL_UPDATE, WPARAM(0), LPARAM(0))
                    };
                }
                Action::None
            } else if id == ID_CHECK_NOW {
                if let Some(owner) = with_state(|s| s.owner) {
                    let _ = unsafe {
                        PostMessageW(Some(owner), WM_APP_CHECK_UPDATE, WPARAM(0), LPARAM(0))
                    };
                }
                Action::None
            } else if id == ID_RELEASE_NOTES {
                open_url(RELEASES_URL);
                Action::None
            } else if id >= ID_TOGGLE_BASE && (code == 0 || code == 5) {
                // BN_CLICKED or BN_DOUBLECLICKED on a toggle.
                let toggle = HWND(lparam.0 as _);
                set_toggle(toggle, !toggle_on(toggle));
                Action::None
            } else {
                Action::None
            }
        }
        WM_NOTIFY => {
            let header = unsafe { &*(lparam.0 as *const NMHDR) };
            let from = header.idFrom as i32;
            if header.code == NM_CUSTOMDRAW && (from == ID_SOURCES || from == ID_VIDEO_LIST) {
                let draw = unsafe { &mut *(lparam.0 as *mut NMLVCUSTOMDRAW) };
                let result = with_state(|s| s.custom_draw(draw)).unwrap_or(CDRF_DODEFAULT);
                return LRESULT(result);
            }
            if header.code == LVN_ITEMCHANGED {
                let change = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                if change.uChanged.0 & LVIF_STATE_FLAG != 0 {
                    let now_selected = change.uNewState & LVIS_SELECTED.0 != 0;
                    let was_selected = change.uOldState & LVIS_SELECTED.0 != 0;
                    if now_selected && !was_selected && change.iItem >= 0 {
                        let index = change.iItem as usize;
                        if from == ID_SOURCES {
                            with_state(|s| s.select_row(Some(index)));
                        } else if from == ID_VIDEO_LIST {
                            with_state(|s| s.select_video(index));
                        }
                    }
                }
            }
            if header.code == NM_CLICK && from == ID_VIDEO_LIST {
                with_state(|s| s.keep_video_selection());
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
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_ID) };
            OPEN_HWND.with(|cell| cell.set(0));
            let state = STATE.with(|cell| cell.borrow_mut().take());
            if let Some(state) = state {
                state.fonts.delete();
                unsafe {
                    let _ = DeleteObject(state.card_brush.into());
                    let _ = DeleteObject(state.input_brush.into());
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
        Action::AddApp(anchor, entries) => {
            if let Some(exe) = pick_application(hwnd, anchor, &entries)
                && let Some(Some(problem)) = with_state(|s| s.add_application(exe))
            {
                util::warning_box(Some(hwnd), &problem);
            }
            return LRESULT(0);
        }
        Action::Message(text) => {
            util::warning_box(Some(hwnd), &text);
            return LRESULT(0);
        }
        Action::Invalid(page, text) => {
            with_state(|s| s.show_page(page));
            util::warning_box(Some(hwnd), &text);
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// LVIF_STATE as a raw flag (the uChanged field of NMLISTVIEW).
const LVIF_STATE_FLAG: u32 = 0x8;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_letterboxes_and_pillarboxes() {
        let area = rect(0, 0, 320, 180);
        assert_eq!(fit(area, 1920, 1080), area);
        let tall = fit(area, 1080, 1920);
        assert_eq!(tall.bottom - tall.top, 180);
        assert!(tall.right - tall.left < 110);
        let wide = fit(area, 3440, 1440);
        assert_eq!(wide.right - wide.left, 320);
        assert!(wide.bottom - wide.top < 180);
    }

    #[test]
    fn level_scale_is_logarithmic() {
        assert_eq!(level_position(0.0), 0.0);
        assert!((level_position(1.0) - 1.0).abs() < 1e-6);
        // -20 dB sits two thirds of the way on a 60 dB scale.
        assert!((level_position(0.1) - 2.0 / 3.0).abs() < 1e-4);
    }

    #[test]
    fn exe_stem_keeps_case() {
        assert_eq!(exe_stem("Discord.EXE"), "Discord");
        assert_eq!(exe_stem("game"), "game");
    }
}

#[cfg(test)]
mod draw_tests {
    use super::*;

    #[test]
    fn drawing_empty_text_is_safe() {
        let fonts = Fonts::new(96);
        let hdc = unsafe { CreateCompatibleDC(None) };
        let r = rect(0, 0, 200, 40);
        draw_wrapped(hdc, r, "", fonts.small, TEXT);
        draw_text(hdc, r, "", fonts.small, TEXT, false);
        draw_centered(hdc, r, "", fonts.small, TEXT);
        assert_eq!(text_width(hdc, "", fonts.small), 0);
        let _ = unsafe { DeleteDC(hdc) };
        fonts.delete();
    }
}

#[cfg(test)]
mod palette_tests {
    use super::*;

    /// `tone` matches on the light values, so two equal ones would make the
    /// second one take the dark color of the first.
    #[test]
    fn light_colors_are_distinct() {
        for (i, a) in TONED.iter().enumerate() {
            for b in &TONED[i + 1..] {
                assert_ne!(a, b, "two palette colors share the value {a:06x}");
            }
        }
    }
}
