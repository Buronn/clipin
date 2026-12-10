//! Settings window in the style of the Windows 11 settings app: a sidebar
//! with sections and, per section, white cards with one setting each
//! (title and description on the left, the control on the right).
//!
//! Real Win32 controls are used for input; titles, descriptions, cards and
//! the sidebar are painted. Every control belongs to one page and is only
//! visible while that page is shown.
//!
//! The window is modeless and lives on the UI thread. Like the main window,
//! its state sits in a thread-local `RefCell`, and anything modal (message
//! boxes, the folder picker, DestroyWindow) runs only after the state borrow
//! has been released.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject,
    DrawFocusRect, DrawTextW, Ellipse, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, GetStockObject,
    HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect, NULL_PEN, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    PS_SOLID, RoundRect, SRCCOPY, ScreenToClient, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, HKM_GETHOTKEY, HKM_SETHOTKEY, HOTKEY_CLASSW, HOTKEYF_ALT, HOTKEYF_CONTROL,
    HOTKEYF_SHIFT, LIST_VIEW_ITEM_STATE_FLAGS, LVCF_WIDTH, LVCOLUMNW, LVIF_TEXT, LVIS_FOCUSED,
    LVIS_SELECTED, LVIS_STATEIMAGEMASK, LVITEMW, LVM_DELETEITEM, LVM_ENSUREVISIBLE,
    LVM_GETITEMSTATE, LVM_INSERTCOLUMNW, LVM_INSERTITEMW, LVM_SETEXTENDEDLISTVIEWSTYLE,
    LVM_SETITEMSTATE, LVN_ITEMCHANGED, LVS_EX_CHECKBOXES, LVS_EX_DOUBLEBUFFER,
    LVS_EX_FULLROWSELECT, LVS_NOCOLUMNHEADER, LVS_REPORT, LVS_SHOWSELALWAYS, LVS_SINGLESEL, NMHDR,
    NMLISTVIEW, ODS_FOCUS, SetWindowTheme, TBM_SETPOS, TBM_SETRANGEMAX, TBM_SETRANGEMIN, TBS_HORZ,
    TBS_NOTICKS, TRACKBAR_CLASSW, UDM_SETPOS32, UDM_SETRANGE32, UDS_ALIGNRIGHT, UDS_ARROWKEYS,
    UDS_AUTOBUDDY, UDS_NOTHOUSANDS, UDS_SETBUDDYINT, UPDOWN_CLASSW, WC_BUTTONW, WC_COMBOBOXW,
    WC_EDITW, WC_LISTVIEWW, WC_STATICW, WM_MOUSELEAVE,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL,
    VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_OWNERDRAW, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWN,
    CBS_DROPDOWNLIST, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, ES_AUTOHSCROLL,
    ES_NUMBER, GWLP_USERDATA, GetClientRect, GetCursorPos, GetParent, GetSystemMetrics,
    GetWindowLongPtrW, HICON, HMENU, ICON_BIG, ICON_SMALL, IDC_ARROW, IDC_HAND, IDCANCEL, IDOK,
    IsDialogMessageW, IsWindow, LoadCursorW, MSG, PostMessageW, RegisterClassExW, SM_CXICON,
    SM_CXSCREEN, SM_CXSMICON, SM_CYSCREEN, SW_HIDE, SW_SHOW, SW_SHOWNORMAL, SendMessageW,
    SetCursor, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DRAWITEM,
    WM_ERASEBKGND, WM_HSCROLL, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_NOTIFY, WM_PAINT,
    WM_SETCURSOR, WM_SETICON, WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_CONTROLPARENT, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VSCROLL,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use super::icon::{self, IconState};
use super::util::{self, scale};
use super::{WM_APP_CHECK_UPDATE, WM_APP_SETTINGS_DONE};
use crate::audio::{aac, devices};
use crate::config::{self, ApplicationConfig, Config, MicrophoneConfig};
use crate::hotkey::{self, Hotkey};
use crate::{d3d, process, update};

const CLASS_NAME: PCWSTR = w!("ClipinSettings");
const TBM_GETPOS: u32 = 0x0400;
/// Static control style: center the text vertically.
const SS_CENTERIMAGE: u32 = 0x200;
const RELEASES_URL: &str = "https://github.com/Buronn/clipin/releases";

// Control ids that need WM_COMMAND handling.
const ID_BROWSE: i32 = 100;
const ID_SOURCES: i32 = 101;
const ID_VOLUME: i32 = 102;
const ID_RECORD: i32 = 103;
const ID_ADD_APP: i32 = 104;
const ID_REMOVE_APP: i32 = 105;
const ID_CHECK_NOW: i32 = 106;
const ID_RELEASE_NOTES: i32 = 107;
/// Toggles use ids from here up.
const ID_TOGGLE_BASE: i32 = 200;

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

// Colors (light theme, as in the Windows 11 settings app).
const BACKGROUND: u32 = rgb(243, 243, 243);
const CARD: u32 = rgb(255, 255, 255);
const CARD_BORDER: u32 = rgb(229, 229, 229);
const NAV_SELECTED: u32 = rgb(233, 233, 233);
const NAV_HOVER: u32 = rgb(237, 237, 237);
const ACCENT: u32 = rgb(0, 103, 192);
const TEXT: u32 = rgb(27, 27, 27);
const TEXT_SECONDARY: u32 = rgb(96, 96, 96);
const TOGGLE_OFF_BORDER: u32 = rgb(135, 135, 135);
const TOGGLE_OFF_KNOB: u32 = rgb(93, 93, 93);

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

// Layout in 96-DPI pixels.
const CLIENT_W: i32 = 820;
const CLIENT_H: i32 = 680;
const SIDEBAR_W: i32 = 210;
const CONTENT_X: i32 = SIDEBAR_W + 20;
const CONTENT_W: i32 = CLIENT_W - CONTENT_X - 28;
const CONTENT_TOP: i32 = 76;
const FOOTER_H: i32 = 64;
const NAV_TOP: i32 = 92;
const NAV_H: i32 = 40;
const CARD_PAD: i32 = 18;
const CARD_GAP: i32 = 4;
const SECTION_H: i32 = 34;
const FIELD_H: i32 = 28;
const TOGGLE_W: i32 = 40;
const TOGGLE_H: i32 = 20;
const LIST_H: i32 = 150;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    General,
    Video,
    Audio,
    Updates,
}

const PAGES: [(Page, &str, &str); 4] = [
    (Page::General, "General", "\u{E713}"),
    (Page::Video, "Video", "\u{E714}"),
    (Page::Audio, "Audio", "\u{E767}"),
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
    brand: HFONT,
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
            title: make(28, semibold, w!("Segoe UI")),
            brand: make(20, semibold, w!("Segoe UI")),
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
            self.brand,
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

#[derive(Clone, PartialEq)]
enum RowKind {
    System,
    DefaultMicrophone,
    Microphone(String),
    Application(String),
}

struct SourceRow {
    kind: RowKind,
    name: String,
    volume: u32,
    checked: bool,
}

struct Controls {
    buffer: HWND,
    hotkey: HWND,
    output: HWND,
    autostart: HWND,
    record: HWND,
    window_app: HWND,
    method: HWND,
    resolution: HWND,
    fps: HWND,
    bitrate: HWND,
    cursor: HWND,
    sources: HWND,
    volume: HWND,
    volume_label: HWND,
    app_picker: HWND,
    separate: HWND,
    audio_bitrate: HWND,
    check_updates: HWND,
}

struct Settings {
    hwnd: HWND,
    owner: HWND,
    dpi: u32,
    fonts: Fonts,
    icons: [HICON; 2],
    card_brush: HBRUSH,
    base: Config,
    page: Page,
    hover: Option<usize>,
    tracking_mouse: bool,
    texts: Vec<Text>,
    cards: Vec<Card>,
    page_controls: Vec<(Page, HWND)>,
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
    with_state(|s| s.show_page(Page::General));

    unsafe {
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
        self.combo_styled(slot, w, items, selected, CBS_DROPDOWNLIST as u32, 0)
    }

    fn combo_styled(
        &mut self,
        slot: &Slot,
        w: i32,
        items: &[String],
        selected: usize,
        kind: u32,
        id: i32,
    ) -> Result<HWND> {
        self.combo_at(slot.x(w), slot.y(FIELD_H) + 1, w, items, selected, kind, id)
    }

    #[allow(clippy::too_many_arguments)]
    fn combo_at(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        items: &[String],
        selected: usize,
        kind: u32,
        id: i32,
    ) -> Result<HWND> {
        let combo = self.make(
            WC_COMBOBOXW,
            "",
            kind | WS_VSCROLL.0 | WS_TABSTOP.0,
            x,
            y,
            w,
            300,
            id,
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
        self.make(WC_BUTTONW, text, WS_TABSTOP.0, x, y, w, FIELD_H + 2, id)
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
    b.section("Startup");
    let slot = b.row(
        "Start with Windows",
        "Begin recording in the background when you sign in.",
        TOGGLE_W + 44,
    );
    let autostart = b.toggle(&slot, config.start_with_windows)?;

    // Video -------------------------------------------------------------
    b.begin_page(Page::Video, "Video");
    b.section("Source");
    let monitor_list = d3d::list_monitors().unwrap_or_default();
    let mut monitors = vec![String::new()];
    let mut record_labels = vec!["Primary monitor".to_string()];
    for m in &monitor_list {
        monitors.push(m.output_name.clone());
        record_labels.push(format!("Monitor {}", m.label()));
    }
    record_labels.push("An application's window".into());
    let record_index = if !config.video.window_app.is_empty() {
        record_labels.len() - 1
    } else {
        monitors
            .iter()
            .position(|n| !n.is_empty() && n.eq_ignore_ascii_case(&config.video.monitor))
            .unwrap_or(0)
    };
    let slot = b.row(
        "Record",
        "A whole monitor, or only the window of one application.",
        240,
    );
    let record = b.combo_styled(
        &slot,
        240,
        &record_labels,
        record_index,
        CBS_DROPDOWNLIST as u32,
        ID_RECORD,
    )?;
    let slot = b.row(
        "Application",
        "Executable to follow, e.g. game.exe. The monitor is recorded while it is closed.",
        240,
    );
    let window_app = b.combo_styled(
        &slot,
        240,
        &running_apps(),
        usize::MAX,
        CBS_DROPDOWN as u32 | ES_AUTOHSCROLL as u32,
        0,
    )?;
    util::set_window_text(window_app, &config.video.window_app);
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

    b.section("Quality");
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
        CBS_DROPDOWNLIST as u32,
        0,
    )?;
    let fps = b.combo(&slot, 110, &fps_labels, fps_index)?;
    let slot = b.row(
        "Bitrate (Mbps)",
        "Higher looks better and uses more memory and disk.",
        96,
    );
    let bitrate = b.number(&slot, config.video.bitrate_mbps, 1, 150)?;
    let slot = b.row("Show the mouse cursor", "", TOGGLE_W + 44);
    let cursor = b.toggle(&slot, config.video.capture_cursor)?;

    // Audio -------------------------------------------------------------
    b.begin_page(Page::Audio, "Audio");
    b.section("Sources");
    let rows = source_rows(&config);
    let list_card = b.block(LIST_H);
    let sources = b.make(
        WC_LISTVIEWW,
        "",
        LVS_REPORT | LVS_NOCOLUMNHEADER | LVS_SINGLESEL | LVS_SHOWSELALWAYS | WS_TABSTOP.0,
        list_card.left + 8,
        list_card.top + 8,
        CONTENT_W - 16,
        LIST_H - 16,
        ID_SOURCES,
    )?;
    let _ = unsafe { SetWindowTheme(sources, w!("Explorer"), PCWSTR::null()) };
    let ex = (LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize;
    send(sources, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex);
    let column = LVCOLUMNW {
        mask: LVCF_WIDTH,
        cx: scale(CONTENT_W - 16 - 24, dpi),
        ..Default::default()
    };
    send(sources, LVM_INSERTCOLUMNW, 0, &column as *const _ as isize);

    let slot = b.row("Volume", "Of the source selected in the list.", 200 + 52);
    let volume = b.make(
        TRACKBAR_CLASSW,
        "",
        TBS_HORZ | TBS_NOTICKS | WS_TABSTOP.0,
        slot.x(200 + 52),
        slot.y(30),
        200,
        30,
        ID_VOLUME,
    )?;
    send(volume, TBM_SETRANGEMIN, 0, 0);
    send(volume, TBM_SETRANGEMAX, 1, 200);
    let volume_label = b.make(
        WC_STATICW,
        "",
        SS_CENTERIMAGE,
        slot.x(48),
        slot.y(22),
        48,
        22,
        0,
    )?;

    let slot = b.row(
        "Application audio",
        "What one program plays, in its own track.",
        176 + 8 + 64 + 8 + 80,
    );
    let app_picker = b.combo_at(
        slot.x(176 + 8 + 64 + 8 + 80),
        slot.y(FIELD_H) + 1,
        176,
        &running_apps(),
        usize::MAX,
        CBS_DROPDOWN as u32 | ES_AUTOHSCROLL as u32,
        0,
    )?;
    b.button(
        "Add",
        slot.x(64 + 8 + 80),
        slot.y(FIELD_H + 2),
        64,
        ID_ADD_APP,
    )?;
    b.button("Remove", slot.x(80), slot.y(FIELD_H + 2), 80, ID_REMOVE_APP)?;

    b.section("Tracks");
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
    let slot = b.row("Check now", "The result is shown as a notification.", 130);
    b.button(
        "Check now",
        slot.x(130),
        slot.y(FIELD_H + 2),
        130,
        ID_CHECK_NOW,
    )?;

    // Footer (on every page) --------------------------------------------
    let footer_y = CLIENT_H - FOOTER_H + (FOOTER_H - 32) / 2;
    let save = b.make(
        WC_BUTTONW,
        "Save",
        windows::Win32::UI::WindowsAndMessaging::BS_DEFPUSHBUTTON as u32 | WS_TABSTOP.0,
        CLIENT_W - 28 - 2 * 100 - 8,
        footer_y,
        100,
        32,
        IDOK.0,
    )?;
    let cancel = b.make(
        WC_BUTTONW,
        "Cancel",
        WS_TABSTOP.0,
        CLIENT_W - 28 - 100,
        footer_y,
        100,
        32,
        IDCANCEL.0,
    )?;
    // Footer buttons are not tied to a page.
    page_controls.retain(|(_, h)| *h != save && *h != cancel);
    for control in [save, cancel] {
        unsafe {
            let _ = ShowWindow(control, SW_SHOW);
        }
    }

    let card_brush = unsafe { CreateSolidBrush(COLORREF(CARD)) };
    let mut state = Settings {
        hwnd,
        owner: input.owner,
        dpi,
        fonts,
        icons,
        card_brush,
        base: config,
        page: Page::General,
        hover: None,
        tracking_mouse: false,
        texts,
        cards,
        page_controls,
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
            autostart,
            record,
            window_app,
            method,
            resolution,
            fps,
            bitrate,
            cursor,
            sources,
            volume,
            volume_label,
            app_picker,
            separate,
            audio_bitrate,
            check_updates,
        },
    };
    state.fill_source_list();
    state.update_window_app_enabled();
    Ok(state)
}

/// Executables with a visible window, for the application pickers.
fn running_apps() -> Vec<String> {
    let mut apps: Vec<String> = process::list_windows()
        .into_iter()
        .map(|w| w.exe)
        .filter(|exe| !exe.eq_ignore_ascii_case("explorer.exe"))
        .collect();
    apps.sort_by_key(|a| a.to_lowercase());
    apps.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    apps
}

/// Rows of the audio source list: system audio, default microphone, every
/// connected microphone, configured microphones that are not connected
/// now, and configured applications.
fn source_rows(config: &Config) -> Vec<SourceRow> {
    let mut rows = vec![SourceRow {
        kind: RowKind::System,
        name: "System audio (everything you hear)".into(),
        volume: config.audio.system_volume,
        checked: config.audio.system_audio,
    }];
    let mic = |id: &str| config.audio.microphones.iter().find(|m| m.id == id);
    rows.push(SourceRow {
        kind: RowKind::DefaultMicrophone,
        name: "Microphone: default device".into(),
        volume: mic("").map(|m| m.volume).unwrap_or(100),
        checked: mic("").is_some(),
    });
    let connected = devices::list_microphones().unwrap_or_default();
    for device in &connected {
        rows.push(SourceRow {
            kind: RowKind::Microphone(device.id.clone()),
            name: format!("Microphone: {}", device.name),
            volume: mic(&device.id).map(|m| m.volume).unwrap_or(100),
            checked: mic(&device.id).is_some(),
        });
    }
    for m in &config.audio.microphones {
        if !m.id.is_empty() && !connected.iter().any(|d| d.id == m.id) {
            rows.push(SourceRow {
                kind: RowKind::Microphone(m.id.clone()),
                name: format!("Microphone: {} (disconnected)", m.name),
                volume: m.volume,
                checked: true,
            });
        }
    }
    for app in &config.audio.applications {
        rows.push(app_row(app));
    }
    rows
}

fn app_row(app: &ApplicationConfig) -> SourceRow {
    SourceRow {
        kind: RowKind::Application(app.exe.clone()),
        name: format!("Application: {} ({})", app.display_name(), app.exe),
        volume: app.volume,
        checked: true,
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

impl Settings {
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
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
        if let Some(control) = first {
            let _ = unsafe { SetFocus(Some(control)) };
        }
    }

    fn fill_source_list(&mut self) {
        while send(self.c.sources, LVM_DELETEITEM, 0, 0) != 0 {}
        for (index, row) in self.rows.iter().enumerate() {
            let mut text: Vec<u16> = row.name.encode_utf16().chain(std::iter::once(0)).collect();
            let item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: index as i32,
                pszText: PWSTR(text.as_mut_ptr()),
                ..Default::default()
            };
            send(
                self.c.sources,
                LVM_INSERTITEMW,
                0,
                &item as *const _ as isize,
            );
            set_item_state(
                self.c.sources,
                index,
                if row.checked { 2 << 12 } else { 1 << 12 },
                LVIS_STATEIMAGEMASK.0,
            );
        }
        let select = self
            .selected
            .unwrap_or(0)
            .min(self.rows.len().saturating_sub(1));
        if !self.rows.is_empty() {
            set_item_state(
                self.c.sources,
                select,
                LVIS_SELECTED.0 | LVIS_FOCUSED.0,
                LVIS_SELECTED.0 | LVIS_FOCUSED.0,
            );
        }
        if !self.rows.is_empty() {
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
            self.rows[i].volume = pos;
            self.update_volume_label();
        }
    }

    fn add_application(&mut self) -> Option<String> {
        let mut exe = util::window_text(self.c.app_picker).trim().to_string();
        if exe.is_empty() {
            return Some(
                "Pick a running application from the list or type the name of its \
                 executable, e.g. discord.exe."
                    .into(),
            );
        }
        if !exe.to_ascii_lowercase().ends_with(".exe") {
            exe.push_str(".exe");
        }
        self.sync_checks();
        let exists = self
            .rows
            .iter()
            .any(|r| matches!(&r.kind, RowKind::Application(e) if e.eq_ignore_ascii_case(&exe)));
        if exists {
            return Some(format!("{exe} is already in the list."));
        }
        self.rows.push(app_row(&ApplicationConfig {
            exe,
            ..Default::default()
        }));
        self.selected = Some(self.rows.len() - 1);
        self.fill_source_list();
        util::set_window_text(self.c.app_picker, "");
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

    fn update_window_app_enabled(&self) {
        let window_mode = Self::combo_index(self.c.record) == self.monitors.len();
        unsafe {
            let _ = EnableWindow(self.c.window_app, window_mode);
        }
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

        let record = Self::combo_index(self.c.record);
        if record < self.monitors.len() {
            config.video.monitor = self.monitors[record].clone();
            config.video.window_app.clear();
        } else {
            let mut exe = util::window_text(self.c.window_app).trim().to_string();
            if exe.is_empty() {
                return Err(invalid(
                    Page::Video,
                    "Choose the application whose window should be recorded.",
                ));
            }
            if !exe.to_ascii_lowercase().ends_with(".exe") {
                exe.push_str(".exe");
            }
            config.video.window_app = exe;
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
            .map_err(|_| invalid(Page::Video, "The video bitrate must be a number."))?;
        if !(1..=150).contains(&bitrate) {
            return Err(invalid(
                Page::Video,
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
                RowKind::Microphone(id) if row.checked => {
                    let name = row
                        .name
                        .trim_start_matches("Microphone: ")
                        .trim_end_matches(" (disconnected)")
                        .to_string();
                    config.audio.microphones.push(MicrophoneConfig {
                        id: id.clone(),
                        name,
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

        // Sidebar: brand and navigation.
        unsafe { SetBkMode(hdc, TRANSPARENT) };
        draw_text(
            hdc,
            self.scaled(rect(24, 26, SIDEBAR_W - 40, 28)),
            "Clipin",
            self.fonts.brand,
            TEXT,
            false,
        );
        draw_text(
            hdc,
            self.scaled(rect(24, 54, SIDEBAR_W - 40, 18)),
            "Instant replay",
            self.fonts.small,
            TEXT_SECONDARY,
            false,
        );
        for (i, (page, label, glyph)) in PAGES.iter().enumerate() {
            let r = self.scaled(self.nav_rect(i));
            let selected = *page == self.page;
            if selected || self.hover == Some(i) {
                let color = if selected { NAV_SELECTED } else { NAV_HOVER };
                round_rect(hdc, r, d(6), color, None);
            }
            if selected {
                let bar = RECT {
                    left: r.left,
                    top: r.top + d(12),
                    right: r.left + d(3),
                    bottom: r.bottom - d(12),
                };
                round_rect(hdc, bar, d(3), ACCENT, None);
            }
            let icon = RECT {
                left: r.left + d(14),
                ..r
            };
            draw_text(hdc, icon, glyph, self.fonts.icon, TEXT, false);
            let text = RECT {
                left: r.left + d(44),
                ..r
            };
            draw_text(hdc, text, label, self.fonts.body, TEXT, false);
        }

        // Page cards and texts.
        for card in self.cards.iter().filter(|c| c.page == self.page) {
            round_rect(hdc, self.scaled(card.rect), d(8), CARD, Some(CARD_BORDER));
        }
        for t in self.texts.iter().filter(|t| t.page == self.page) {
            let r = self.scaled(t.rect);
            if t.wrap {
                draw_wrapped(hdc, r, &t.text, self.fonts.get(t.font), t.color);
            } else {
                draw_text(hdc, r, &t.text, self.fonts.get(t.font), t.color, false);
            }
        }

        // Footer.
        let footer_top = d(CLIENT_H - FOOTER_H);
        fill(
            hdc,
            RECT {
                left: d(SIDEBAR_W),
                top: footer_top,
                right: client.right,
                bottom: footer_top + 1,
            },
            CARD_BORDER,
        );
        draw_text(
            hdc,
            RECT {
                left: d(CONTENT_X),
                top: footer_top,
                right: d(CLIENT_W - 28 - 2 * 100 - 24),
                bottom: client.bottom,
            },
            "Video and audio changes restart the recording.",
            self.fonts.small,
            TEXT_SECONDARY,
            false,
        );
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
}

fn fill(hdc: HDC, r: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        FillRect(hdc, &r, brush);
        let _ = DeleteObject(brush.into());
    }
}

fn round_rect(hdc: HDC, r: RECT, radius: i32, color: u32, border: Option<u32>) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        let pen: HGDIOBJ = match border {
            Some(border) => CreatePen(PS_SOLID, 1, COLORREF(border)).into(),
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

fn ellipse(hdc: HDC, r: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        let old_brush = SelectObject(hdc, brush.into());
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        let _ = Ellipse(hdc, r.left, r.top, r.right + 1, r.bottom + 1);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(brush.into());
    }
}

fn draw_text(hdc: HDC, mut r: RECT, text: &str, font: HFONT, color: u32, right: bool) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let old = SelectObject(hdc, font.into());
        SetTextColor(hdc, COLORREF(color));
        let align = if right {
            windows::Win32::Graphics::Gdi::DT_RIGHT
        } else {
            DT_LEFT
        };
        DrawTextW(
            hdc,
            &mut wide,
            &mut r,
            align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        SelectObject(hdc, old);
    }
}

fn draw_wrapped(hdc: HDC, mut r: RECT, text: &str, font: HFONT, color: u32) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let old = SelectObject(hdc, font.into());
        SetTextColor(hdc, COLORREF(color));
        DrawTextW(
            hdc,
            &mut wide,
            &mut r,
            DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        SelectObject(hdc, old);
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
        WM_DRAWITEM => {
            let item = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
            if with_state(|s| s.draw_toggle(item)).is_some() {
                return LRESULT(1);
            }
            Action::None
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            // Controls sit on white cards.
            let hdc = HDC(wparam.0 as _);
            if let Some(brush) = with_state(|s| s.card_brush) {
                unsafe {
                    SetBkColor(hdc, COLORREF(CARD));
                    SetTextColor(hdc, COLORREF(TEXT));
                }
                return LRESULT(brush.0 as isize);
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
            } else if id == IDCANCEL.0 {
                Action::Close
            } else if id == ID_BROWSE {
                with_state(|s| Action::Browse(s.c.output, util::window_text(s.c.output)))
                    .unwrap_or(Action::None)
            } else if id == ID_RECORD && code == CBN_SELCHANGE {
                with_state(|s| s.update_window_app_enabled());
                Action::None
            } else if id == ID_ADD_APP {
                with_state(|s| s.add_application())
                    .flatten()
                    .map(Action::Message)
                    .unwrap_or(Action::None)
            } else if id == ID_REMOVE_APP {
                with_state(|s| s.remove_application())
                    .flatten()
                    .map(Action::Message)
                    .unwrap_or(Action::None)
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
                state.fonts.delete();
                unsafe {
                    let _ = DeleteObject(state.card_brush.into());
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
