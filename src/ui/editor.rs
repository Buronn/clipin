//! Clip editor: preview a clip, pick the part to keep, choose which audio
//! tracks go along, and export it as MP4, M4A, MP3 or WAV.
//!
//! The window is painted by hand with the palette of the settings window.
//! The preview is Media Foundation's simple player (MFPlay) in a child
//! window, polled on a timer. Waveforms and exports run on worker threads
//! and report back with a posted message.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BITMAP, BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, ClientToScreen,
    CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DeleteDC, DeleteObject, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, GetObjectW, HBITMAP,
    HBRUSH, HDC, HFONT, IntersectClipRect, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    SRCCOPY, ScreenToClient, SelectClipRgn, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAudioStreamVolume, IMFGetService, IMFMediaSink, IMFPMediaItem, IMFPMediaPlayer,
    MF_MT_MAJOR_TYPE, MFCreateAudioRenderer, MFMediaType_Audio, MFMediaType_Video,
    MFP_MEDIAPLAYER_STATE_PAUSED, MFP_MEDIAPLAYER_STATE_PLAYING, MFP_MEDIAPLAYER_STATE_STOPPED,
    MFP_OPTION_NONE, MFPCreateMediaPlayer, MR_STREAM_VOLUME_SERVICE,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PropVariantClear, PropVariantToGUID, PropVariantToInt64,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Variant::VT_I8;
use windows::Win32::UI::Controls::{EM_SETSEL, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F2, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_UP,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    DefSubclassProc, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog, IFileOpenDialog,
    IShellItem, RemoveWindowSubclass, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CS_DBLCLKS, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, GetClientRect, GetMessageW, GetParent,
    GetSystemMetrics, HTCLIENT, HWND_BOTTOM, IDC_ARROW, IDC_HAND, IDC_SIZEWE, IsWindow, KillTimer,
    LoadCursorW, LoadIconW, MF_SEPARATOR, MF_STRING, MINMAXINFO, MSG, MoveWindow, PostMessageW,
    PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetCursor,
    SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CHAR, WM_CLOSE,
    WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN,
    WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCDESTROY, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_BORDER,
    WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::{GUID, HSTRING, Interface, PCWSTR, w};

use super::library::{self, Entry};
use super::settings::{
    ACCENT, ACCENT_TEXT, BACKGROUND, BUTTON_HOVER_BORDER, BUTTON_PRESSED, CARD, CARD_BORDER,
    DANGER, NAV_HOVER, NAV_SELECTED, ON_ACCENT, PREVIEW_BG, PREVIEW_TEXT, ROW, TEXT,
    TEXT_SECONDARY, TOGGLE_OFF_BORDER, draw_label, draw_text, fill, round_rect, text_width, tone,
};
use super::util::{self, scale};
use super::{settings, theme};
use crate::clock::TICKS_PER_SECOND;
use crate::config::Config;
use crate::demux::{self, Media};
use crate::edit::{self, Export, Format};
use crate::mf::{ComGuard, MfGuard};
use crate::{log_error, log_info, log_warn};

const CLASS_NAME: PCWSTR = w!("ClipinEditor");
const VIDEO_CLASS: PCWSTR = w!("ClipinEditorVideo");
/// A worker finished: read the event channel.
const WM_APP_EVENT: u32 = WM_APP + 40;
/// The rename box is done: wparam 1 to keep the new name, 0 to cancel.
const WM_APP_RENAME: u32 = WM_APP + 41;
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 30;
/// Waveform resolution over the whole clip.
const WAVE_BUCKETS: usize = 1600;
/// Minimum time between two seeks while dragging.
const SEEK_INTERVAL_MS: u128 = 40;
/// How long the playhead waits for the player to reach a seek target.
const SEEK_SETTLE_MS: u128 = 500;
/// A reported position this close before a seek target counts as there.
const SEEK_SETTLE_MARGIN: i64 = TICKS_PER_SECOND / 20;
/// Set to start the editor without taking the focus (for tests).
const BACKGROUND_ENV: &str = "CLIPIN_EDITOR_BACKGROUND";

// Layout in 96-DPI pixels.
const CLIENT_W: i32 = 1450;
const CLIENT_H: i32 = 780;
const MIN_W: i32 = 1090;
const MIN_H: i32 = 560;
const MARGIN: i32 = 16;
const HEADER_H: i32 = 60;
const FOOTER_H: i32 = 64;
const TRANSPORT_H: i32 = 44;
const TIMELINE_H: i32 = 44;
const TRACK_H: i32 = 30;
const LABEL_W: i32 = 200;
const BUTTON_H: i32 = 32;
const SEGMENT_W: i32 = 58;
const HANDLE_GRAB: i32 = 7;
// Gallery of the clips folder, on the left.
const SIDEBAR_W: i32 = 330;
const ITEM_H: i32 = 72;
const THUMB_W: i32 = 96;
const THUMB_H: i32 = 54;
/// How often the clips folder is read again.
const SCAN_INTERVAL_MS: u128 = 2000;

/// Name the recorder gives the track that mixes all audio sources.
const MIX_TRACK: &str = "Mix";
const GLYPH_PLAY: &str = "\u{E768}";
const GLYPH_PAUSE: &str = "\u{E769}";
const GLYPH_PREVIOUS: &str = "\u{E892}";
const GLYPH_NEXT: &str = "\u{E893}";
const GLYPH_FOLDER: &str = "\u{E838}";
const GLYPH_OPEN: &str = "\u{E8E5}";
const GLYPH_CHECK: &str = "\u{E73E}";
const GLYPH_VIDEO: &str = "\u{E714}";
const GLYPH_AUDIO: &str = "\u{E8D6}";

thread_local! {
    static STATE: RefCell<Option<Editor>> = const { RefCell::new(None) };
    static OPEN_HWND: Cell<isize> = const { Cell::new(0) };
    /// Started with `--edit`: closing the editor ends the process.
    static STANDALONE: Cell<bool> = const { Cell::new(false) };
}

fn with_state<R>(f: impl FnOnce(&mut Editor) -> R) -> Option<R> {
    STATE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(f),
        Err(_) => None,
    })
}

// ---------------------------------------------------------------------------
// Public entry points

pub fn register_class(instance: HINSTANCE) -> Result<()> {
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    let main = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(editor_proc),
        hInstance: instance,
        lpszClassName: CLASS_NAME,
        hCursor: cursor,
        // The application icon embedded by build.rs (group 1).
        hIcon: unsafe { LoadIconW(Some(instance), PCWSTR(1 as _)) }.unwrap_or_default(),
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&main) } == 0 {
        bail!("cannot register the editor window class");
    }
    let video = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(video_proc),
        hInstance: instance,
        lpszClassName: VIDEO_CLASS,
        hCursor: cursor,
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&video) } == 0 {
        bail!("cannot register the editor video class");
    }
    Ok(())
}

/// Opens the editor with the gallery of `folder` and, if given, `path`
/// loaded; reuses the window when it is already open.
pub fn open(path: Option<&Path>, folder: &Path, dark: bool) -> Result<()> {
    let activate = std::env::var_os(BACKGROUND_ENV).is_none();
    let raw = OPEN_HWND.with(Cell::get);
    if raw != 0 && unsafe { IsWindow(Some(HWND(raw as _))) }.as_bool() {
        let hwnd = HWND(raw as _);
        let loaded = with_state(|e| {
            if e.library_dir != folder {
                e.library_dir = folder.to_path_buf();
                e.scroll = 0;
            }
            e.rescan();
            match path {
                Some(path) => e.load(path),
                None => Ok(()),
            }
        });
        match loaded {
            Some(Err(e)) => return Err(e),
            None => bail!("the editor is busy"),
            Some(Ok(())) => {}
        }
        if activate {
            let _ = unsafe { SetForegroundWindow(hwnd) };
        }
        return Ok(());
    }

    let media = match path {
        Some(path) => Some(Arc::new(demux::read(path)?)),
        None => None,
    };
    let dpi = unsafe { GetDpiForSystem() };
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
    let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: scale(CLIENT_W, dpi),
        bottom: scale(CLIENT_H, dpi),
    };
    let _ = unsafe { AdjustWindowRectExForDpi(&mut rect, style, false, WINDOW_EX_STYLE(0), dpi) };
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    let x = ((unsafe { GetSystemMetrics(SM_CXSCREEN) } - width) / 2).max(0);
    let y = ((unsafe { GetSystemMetrics(SM_CYSCREEN) } - height) / 2).max(0);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            w!("Clipin Editor"),
            style,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .context("cannot create the editor window")?;
    let video = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            VIDEO_CLASS,
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            10,
            10,
            Some(hwnd),
            None,
            Some(instance),
            None,
        )
    } {
        Ok(v) => v,
        Err(e) => {
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(e).context("cannot create the video window");
        }
    };

    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let (events_tx, events_rx) = channel();
    let mut editor = Editor {
        hwnd,
        video,
        dpi,
        fonts: Fonts::new(dpi),
        _mf: MfGuard::start().ok(),
        clip: None,
        player: None,
        position: 0,
        playing: false,
        selection: (0, 0),
        format: Format::Mp4,
        merge: false,
        drag: None,
        hot: None,
        pressed: None,
        busy: false,
        status: None,
        last_export: Vec::new(),
        pending_seek: None,
        seek_target: None,
        scrubbing: false,
        last_seek: Instant::now(),
        events_tx,
        events_rx,
        tracking: false,
        load_id: 0,
        library_dir: folder.to_path_buf(),
        entries: Vec::new(),
        thumbs: HashMap::new(),
        requested: HashMap::new(),
        scroll: 0,
        last_scan: Instant::now(),
        rename: None,
        edit_brush: None,
    };
    settings::set_dark(dark);
    theme::allow_dark(hwnd, dark);
    theme::title_bar(hwnd, dark);
    if let (Some(path), Some(media)) = (path, media) {
        editor.set_clip(path, media);
    }
    STATE.with(|cell| *cell.borrow_mut() = Some(editor));
    OPEN_HWND.with(|cell| cell.set(hwnd.0 as isize));
    with_state(|e| {
        e.rescan();
        if let Some(i) = e.current_index() {
            e.ensure_visible(i);
        }
        e.layout_video();
    });
    unsafe {
        let _ = SetTimer(Some(hwnd), TIMER_ID, TIMER_MS, None);
        if activate {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
    with_state(|e| e.start_player());
    Ok(())
}

pub fn close() {
    let raw = OPEN_HWND.with(Cell::get);
    if raw != 0 {
        let _ = unsafe { DestroyWindow(HWND(raw as _)) };
    }
}

/// `clipin --edit [file]`: the editor on its own, without the tray app.
pub fn run_standalone(path: Option<PathBuf>) -> Result<()> {
    let _com = ComGuard::sta()?;
    let config = Config::load_or_create(&Config::path()).unwrap_or_default();
    // A file given on the command line brings its own folder to the gallery.
    let folder = path
        .as_ref()
        .and_then(|p| p.parent())
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| config.output_dir.clone(), Path::to_path_buf);
    let path = path.or_else(|| newest_clip(&config.output_dir));
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
    register_class(instance)?;
    let dark = theme::is_dark(&config.theme);
    theme::set_app_mode(dark);
    STANDALONE.with(|s| s.set(true));
    open(path.as_deref(), &folder, dark)?;
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

/// The most recently written MP4 in `dir`.
pub fn newest_clip(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
        })
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, entry.path()))
        })
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
}

// ---------------------------------------------------------------------------
// State

struct Fonts {
    body: HFONT,
    small: HFONT,
    section: HFONT,
    heading: HFONT,
    icon: HFONT,
    icon_large: HFONT,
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
            heading: make(18, semibold, w!("Segoe UI")),
            icon: make(14, normal, w!("Segoe MDL2 Assets")),
            icon_large: make(16, normal, w!("Segoe MDL2 Assets")),
        }
    }

    fn delete(&self) {
        for font in [
            self.body,
            self.small,
            self.section,
            self.heading,
            self.icon,
            self.icon_large,
        ] {
            let _ = unsafe { DeleteObject(font.into()) };
        }
    }
}

struct Track {
    name: String,
    enabled: bool,
    /// Peak level per bucket over the whole clip, 0..1 (empty until the
    /// waveforms are computed).
    peaks: Vec<f32>,
}

struct Clip {
    path: PathBuf,
    media: Arc<Media>,
    tracks: Vec<Track>,
    frame: i64,
    info: String,
}

enum Event {
    Waves {
        id: u64,
        peaks: Vec<Vec<f32>>,
    },
    Exported(Result<(Vec<PathBuf>, u128), String>),
    /// Thumbnail (an HBITMAP, 0 for none) and duration of a gallery entry.
    Details {
        path: PathBuf,
        modified: SystemTime,
        bitmap: isize,
        duration: Option<i64>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Play,
    FramePrev,
    FrameNext,
    SetStart,
    SetEnd,
    Open,
    Reveal,
    Format(Format),
    Merge,
    Export,
    Track(usize),
    Timeline,
    StartHandle,
    EndHandle,
    /// An entry of the gallery (index in `Editor::entries`).
    Item(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drag {
    Playhead,
    Start,
    End,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Normal,
    Primary,
    Icon,
    Segment {
        selected: bool,
        first: bool,
        last: bool,
    },
    Check(bool),
}

struct Button {
    hit: Hit,
    rect: RECT,
    label: String,
    glyph: Option<&'static str>,
    style: Style,
    enabled: bool,
}

struct Layout {
    title: RECT,
    info: RECT,
    video: RECT,
    card: RECT,
    time: RECT,
    selection: RECT,
    timeline_label: RECT,
    timeline: RECT,
    /// (label, waveform) per audio track.
    tracks: Vec<(RECT, RECT)>,
    footer: RECT,
    export_label: RECT,
    hint: RECT,
    buttons: Vec<Button>,
}

struct Thumb {
    modified: SystemTime,
    bitmap: Option<HBITMAP>,
    duration: Option<i64>,
}

/// A gallery entry being renamed in place.
struct Rename {
    path: PathBuf,
    edit: HWND,
}

struct Status {
    text: String,
    error: bool,
}

struct Editor {
    hwnd: HWND,
    video: HWND,
    dpi: u32,
    fonts: Fonts,
    _mf: Option<MfGuard>,
    clip: Option<Clip>,
    player: Option<Player>,
    /// Playhead (100 ns, on the clip timeline).
    position: i64,
    playing: bool,
    selection: (i64, i64),
    format: Format,
    merge: bool,
    drag: Option<Drag>,
    hot: Option<Hit>,
    pressed: Option<Hit>,
    busy: bool,
    status: Option<Status>,
    last_export: Vec<PathBuf>,
    pending_seek: Option<i64>,
    /// The last seek while playing and when it was made: until the player
    /// reports a position near it, the playhead keeps the target.
    seek_target: Option<(i64, Instant)>,
    /// Playback paused while the playhead is dragged, to resume on release.
    scrubbing: bool,
    last_seek: Instant,
    events_tx: Sender<Event>,
    events_rx: Receiver<Event>,
    tracking: bool,
    load_id: u64,
    /// The gallery: the clips folder, newest first.
    library_dir: PathBuf,
    entries: Vec<Entry>,
    thumbs: HashMap<PathBuf, Thumb>,
    /// Details asked for, by modification time (asked once per version).
    requested: HashMap<PathBuf, SystemTime>,
    scroll: i32,
    last_scan: Instant,
    rename: Option<Rename>,
    edit_brush: Option<HBRUSH>,
}

/// What a handler wants done once the state is no longer borrowed (modal
/// dialogs run their own message loop and would re-enter the window).
enum After {
    Nothing,
    OpenDialog(Option<PathBuf>),
    /// Right-click on a gallery entry, at a screen point.
    ItemMenu(PathBuf, i32, i32),
    Delete(PathBuf),
    Close,
}

impl Editor {
    fn d(&self, v: i32) -> i32 {
        scale(v, self.dpi)
    }

    fn duration(&self) -> i64 {
        self.clip.as_ref().map_or(0, |c| c.media.duration)
    }

    // --- loading -------------------------------------------------------------

    fn load(&mut self, path: &Path) -> Result<()> {
        let media = Arc::new(demux::read(path)?);
        self.player = None;
        self.set_clip(path, media);
        self.start_player();
        if let Some(i) = self.current_index() {
            self.ensure_visible(i);
        }
        self.layout_video();
        self.invalidate();
        Ok(())
    }

    fn set_clip(&mut self, path: &Path, media: Arc<Media>) {
        let frame = media.frame_duration();
        let mut info = Vec::new();
        if let Some((params, _)) = &media.video {
            info.push(format!("{}×{}", params.width, params.height));
            let fps = TICKS_PER_SECOND as f64 / frame as f64;
            info.push(format!("{fps:.0} fps"));
        }
        info.push(format!(
            "{:.1} s",
            media.duration as f64 / TICKS_PER_SECOND as f64
        ));
        info.push(match media.audio.len() {
            1 => "1 audio track".into(),
            n => format!("{n} audio tracks"),
        });
        if let Ok(meta) = std::fs::metadata(path) {
            info.push(format!("{:.1} MB", meta.len() as f64 / 1e6));
        }
        let tracks = media
            .audio
            .iter()
            .map(|(track, _)| Track {
                name: track.name.clone(),
                enabled: true,
                peaks: Vec::new(),
            })
            .collect();
        self.selection = (0, media.duration);
        self.position = 0;
        self.playing = false;
        self.status = None;
        self.last_export.clear();
        self.pending_seek = None;
        if media.video.is_none() && self.format == Format::Mp4 {
            self.format = Format::M4a;
        }
        // Back from an audio file (which moved the format off MP4) to a video.
        let had_video = self.clip.as_ref().is_none_or(|c| c.media.video.is_some());
        if media.video.is_some() && !had_video && self.format == Format::M4a {
            self.format = Format::Mp4;
        }
        self.load_id += 1;
        self.clip = Some(Clip {
            path: path.to_path_buf(),
            media: Arc::clone(&media),
            tracks,
            frame,
            info: info.join("  ·  "),
        });
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        util::set_window_text(self.hwnd, &format!("{name} - Clipin Editor"));
        self.start_waveforms(media);
    }

    fn start_waveforms(&self, media: Arc<Media>) {
        let tx = self.events_tx.clone();
        let hwnd = self.hwnd.0 as isize;
        let id = self.load_id;
        let spawned = std::thread::Builder::new()
            .name("editor-waves".into())
            .spawn(move || {
                let peaks = waveforms(&media);
                let _ = tx.send(Event::Waves { id, peaks });
                post_event(hwnd);
            });
        if let Err(e) = spawned {
            log_warn!("cannot start the waveform thread: {e}");
        }
    }

    fn start_player(&mut self) {
        let Some(clip) = &self.clip else { return };
        if clip.media.video.is_none() {
            return;
        }
        let audio = preview_tracks(&clip.tracks);
        match Player::new(self.video, &clip.path, &audio) {
            Ok(player) => self.player = Some(player),
            Err(e) => {
                log_error!("editor preview: {e:#}");
                self.status = Some(Status {
                    text: format!("No preview: {e}"),
                    error: true,
                });
            }
        }
    }

    /// Recreates the player, keeping the position and playback.
    fn reload_player(&mut self) {
        let position = self.position;
        let playing = self.playing;
        self.player = None;
        self.start_player();
        self.playing = false;
        self.seek(position);
        if playing {
            self.toggle_play();
        }
    }

    // --- playback ------------------------------------------------------------

    fn toggle_play(&mut self) {
        self.scrubbing = false;
        let end = self.duration();
        let frame = self.clip.as_ref().map_or(1, |c| c.frame);
        let Some(player) = &mut self.player else {
            return;
        };
        if self.playing {
            player.pause();
            self.playing = false;
        } else {
            // From the end (of the clip or of the selection), start over at
            // the selection.
            if self.position >= end - frame || self.position >= self.selection.1 - frame / 2 {
                self.position = self.selection.0;
                player.seek(self.position);
            }
            player.play();
            self.playing = true;
        }
        self.invalidate();
    }

    fn seek(&mut self, t: i64) {
        let t = t.clamp(0, self.duration());
        self.position = t;
        self.pending_seek = Some(t);
        self.flush_seek(true);
        self.invalidate();
    }

    fn flush_seek(&mut self, force: bool) {
        let Some(t) = self.pending_seek else { return };
        if !force && self.last_seek.elapsed().as_millis() < SEEK_INTERVAL_MS {
            return;
        }
        if let Some(player) = &mut self.player {
            player.seek(t);
        }
        self.pending_seek = None;
        self.seek_target = self.playing.then(|| (t, Instant::now()));
        self.last_seek = Instant::now();
    }

    fn step(&mut self, frames: i64) {
        if self.playing {
            self.toggle_play();
        }
        let frame = self
            .clip
            .as_ref()
            .map_or(TICKS_PER_SECOND / 60, |c| c.frame);
        // Snap to the frame grid so repeated steps stay on frames.
        let index = (self.position + frame / 2) / frame;
        self.seek((index + frames) * frame);
    }

    fn set_start(&mut self, t: i64) {
        let frame = self.clip.as_ref().map_or(1, |c| c.frame);
        let t = t.clamp(0, (self.selection.1 - frame).max(0));
        self.selection.0 = t;
        self.invalidate();
    }

    fn set_end(&mut self, t: i64) {
        let frame = self.clip.as_ref().map_or(1, |c| c.frame);
        let t = t.clamp(self.selection.0 + frame, self.duration());
        self.selection.1 = t;
        self.invalidate();
    }

    fn on_timer(&mut self) {
        self.flush_seek(self.drag.is_none());
        if self.last_scan.elapsed().as_millis() >= SCAN_INTERVAL_MS {
            self.rescan();
        }
        let duration = self.duration();
        let Some(player) = &mut self.player else {
            return;
        };
        player.poll();
        if !self.playing || self.drag.is_some() {
            return;
        }
        let mut changed = false;
        if let Some(t) = player.position() {
            let t = t.clamp(0, duration);
            // Right after a seek the player still reports the old position
            // for a moment: keep the playhead on the target meanwhile.
            if let Some((target, at)) = self.seek_target {
                let settled = (target - SEEK_SETTLE_MARGIN..target + TICKS_PER_SECOND).contains(&t);
                if !settled && at.elapsed().as_millis() < SEEK_SETTLE_MS {
                    return;
                }
                self.seek_target = None;
            }
            if t != self.position {
                self.position = t;
                changed = true;
            }
        }
        if player.is_stopped() {
            // Reached the end of the clip.
            self.playing = false;
            self.position = duration;
            changed = true;
        }
        if changed {
            self.invalidate();
        }
    }

    fn toggle_track(&mut self, index: usize) {
        let Some(clip) = &mut self.clip else { return };
        if index >= clip.tracks.len() {
            return;
        }
        let before = preview_tracks(&clip.tracks);
        clip.tracks[index].enabled = !clip.tracks[index].enabled;
        let after = preview_tracks(&clip.tracks);
        if before != after {
            // Switch the tracks in the running player; a new one only when it
            // cannot (it interrupts playback).
            let switched = self.player.as_mut().is_some_and(|p| p.set_audio(&after));
            if !switched {
                self.reload_player();
            }
        }
        self.invalidate();
    }

    // --- export --------------------------------------------------------------

    fn export(&mut self) {
        if self.busy {
            return;
        }
        let Some(clip) = &self.clip else { return };
        let tracks: Vec<usize> = clip
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.enabled)
            .map(|(i, _)| i)
            .collect();
        if self.format != Format::Mp4 && tracks.is_empty() {
            self.status = Some(Status {
                text: "Check at least one audio track.".into(),
                error: true,
            });
            self.invalidate();
            return;
        }
        let job = Export {
            start: self.selection.0,
            end: self.selection.1,
            tracks,
            format: self.format,
            merge: self.merge,
        };
        let media = Arc::clone(&clip.media);
        let path = clip.path.clone();
        let tx = self.events_tx.clone();
        let hwnd = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("editor-export".into())
            .spawn(move || {
                let began = Instant::now();
                let result = (|| -> Result<Vec<PathBuf>> {
                    let _com = ComGuard::mta()?;
                    let _mf = MfGuard::start()?;
                    edit::export(&path, &media, &job)
                })()
                .map(|files| (files, began.elapsed().as_millis()))
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(Event::Exported(result));
                post_event(hwnd);
            });
        match spawned {
            Ok(_) => {
                self.busy = true;
                self.status = Some(Status {
                    text: "Exporting...".into(),
                    error: false,
                });
            }
            Err(e) => {
                self.status = Some(Status {
                    text: format!("Cannot start the export: {e}"),
                    error: true,
                });
            }
        }
        self.invalidate();
    }

    fn on_events(&mut self) {
        while let Ok(event) = self.events_rx.try_recv() {
            match event {
                Event::Waves { id, peaks } => {
                    if id != self.load_id {
                        continue;
                    }
                    if let Some(clip) = &mut self.clip {
                        for (track, peaks) in clip.tracks.iter_mut().zip(peaks) {
                            track.peaks = peaks;
                        }
                    }
                }
                Event::Details {
                    path,
                    modified,
                    bitmap,
                    duration,
                } => self.set_details(path, modified, bitmap, duration),
                Event::Exported(result) => {
                    self.busy = false;
                    match result {
                        Ok((files, ms)) => {
                            let names: Vec<String> = files
                                .iter()
                                .filter_map(|f| f.file_name())
                                .map(|n| n.to_string_lossy().into_owned())
                                .collect();
                            log_info!("editor exported {} in {ms} ms", names.join(", "));
                            let text = match names.as_slice() {
                                [one] => format!("Saved {one}"),
                                many => format!("Saved {} files", many.len()),
                            };
                            self.status = Some(Status { text, error: false });
                            self.last_export = files;
                            self.rescan();
                        }
                        Err(e) => {
                            log_error!("editor export failed: {e}");
                            self.status = Some(Status {
                                text: format!("Export failed: {e}"),
                                error: true,
                            });
                        }
                    }
                }
            }
        }
        self.invalidate();
    }

    // --- input ---------------------------------------------------------------

    fn activate(&mut self, hit: Hit) -> After {
        match hit {
            Hit::Play => self.toggle_play(),
            Hit::FramePrev => self.step(-1),
            Hit::FrameNext => self.step(1),
            Hit::SetStart => self.set_start(self.position),
            Hit::SetEnd => self.set_end(self.position),
            Hit::Open => {
                return After::OpenDialog(
                    self.clip
                        .as_ref()
                        .and_then(|c| c.path.parent().map(Path::to_path_buf)),
                );
            }
            Hit::Reveal => {
                if let Some(file) = self.last_export.first() {
                    util::reveal_file(file);
                } else if let Some(clip) = &self.clip {
                    util::reveal_file(&clip.path);
                } else {
                    util::open_folder(&self.library_dir);
                }
            }
            Hit::Format(format) => {
                self.format = format;
                self.invalidate();
            }
            Hit::Merge => {
                self.merge = !self.merge;
                self.invalidate();
            }
            Hit::Export => self.export(),
            Hit::Track(i) => self.toggle_track(i),
            Hit::Item(i) => self.select_entry(i),
            Hit::Timeline | Hit::StartHandle | Hit::EndHandle => {}
        }
        After::Nothing
    }

    fn on_key(&mut self, key: u16) -> After {
        let ctrl = unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0;
        let shift = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
        let second = TICKS_PER_SECOND;
        match key {
            k if k == VK_SPACE.0 => self.toggle_play(),
            k if k == VK_LEFT.0 && shift => self.seek(self.position - second),
            k if k == VK_RIGHT.0 && shift => self.seek(self.position + second),
            k if k == VK_LEFT.0 => self.step(-1),
            k if k == VK_RIGHT.0 => self.step(1),
            k if k == VK_UP.0 => self.seek(self.position - 5 * second),
            k if k == VK_DOWN.0 => self.seek(self.position + 5 * second),
            k if k == VK_HOME.0 => self.seek(self.selection.0),
            k if k == VK_END.0 => self.seek(self.selection.1),
            k if k == VK_RETURN.0 => self.export(),
            k if k == VK_PRIOR.0 => self.step_clip(-1),
            k if k == VK_NEXT.0 => self.step_clip(1),
            k if k == VK_F2.0 => {
                if let Some(path) = self.clip.as_ref().map(|c| c.path.clone()) {
                    self.begin_rename(&path);
                }
            }
            k if k == VK_DELETE.0 => {
                if let Some(clip) = &self.clip {
                    return After::Delete(clip.path.clone());
                }
            }
            k if k == VK_ESCAPE.0 => return After::Close,
            0x49 => self.set_start(self.position), // I
            0x4F if ctrl => return self.activate(Hit::Open),
            0x4F => self.set_end(self.position), // O
            0x45 if ctrl => self.export(),       // Ctrl+E
            0x4D => {
                // M: next format.
                let i = Format::ALL
                    .iter()
                    .position(|&f| f == self.format)
                    .unwrap_or(0);
                self.format = Format::ALL[(i + 1) % Format::ALL.len()];
                self.invalidate();
            }
            k @ 0x31..=0x39 => self.toggle_track(usize::from(k - 0x31)),
            _ => {}
        }
        After::Nothing
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<Hit> {
        if x < self.d(SIDEBAR_W) {
            return self.item_at(x, y).map(Hit::Item);
        }
        let layout = self.layout();
        let inside = |r: &RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        for button in &layout.buttons {
            if button.enabled && inside(&button.rect) {
                return Some(button.hit);
            }
        }
        let tl = layout.timeline;
        let bottom = layout.tracks.last().map_or(tl.bottom, |(_, w)| w.bottom);
        if y >= tl.top
            && y < bottom
            && x >= tl.left - self.d(HANDLE_GRAB)
            && x < tl.right + self.d(HANDLE_GRAB)
        {
            let start_x = self.time_to_x(&tl, self.selection.0);
            let end_x = self.time_to_x(&tl, self.selection.1);
            let grab = self.d(HANDLE_GRAB);
            // On the timeline bar itself the handles win over seeking.
            if y < tl.bottom {
                if (x - end_x).abs() <= grab {
                    return Some(Hit::EndHandle);
                }
                if (x - start_x).abs() <= grab {
                    return Some(Hit::StartHandle);
                }
            }
            if x >= tl.left && x < tl.right {
                return Some(Hit::Timeline);
            }
        }
        for (i, (label, _)) in layout.tracks.iter().enumerate() {
            if inside(label) {
                return Some(Hit::Track(i));
            }
        }
        None
    }

    fn time_to_x(&self, tl: &RECT, t: i64) -> i32 {
        let duration = self.duration().max(1);
        tl.left + ((i128::from(t) * i128::from(tl.right - tl.left)) / i128::from(duration)) as i32
    }

    fn x_to_time(&self, tl: &RECT, x: i32) -> i64 {
        let width = (tl.right - tl.left).max(1);
        let duration = self.duration();
        let t = i128::from(x - tl.left) * i128::from(duration) / i128::from(width);
        let t = (t as i64).clamp(0, duration);
        // Snap to frames.
        let frame = self.clip.as_ref().map_or(1, |c| c.frame).max(1);
        ((t + frame / 2) / frame * frame).min(duration)
    }

    fn on_mouse_down(&mut self, x: i32, y: i32) {
        unsafe {
            let _ = SetFocus(Some(self.hwnd));
        }
        let Some(hit) = self.hit_test(x, y) else {
            return;
        };
        let tl = self.layout().timeline;
        match hit {
            Hit::StartHandle => self.drag = Some(Drag::Start),
            Hit::EndHandle => self.drag = Some(Drag::End),
            Hit::Timeline => {
                // A click jumps there and keeps playing; dragging pauses until
                // the release (see `on_mouse_move`).
                self.drag = Some(Drag::Playhead);
                let t = self.x_to_time(&tl, x);
                self.position = t;
                self.pending_seek = Some(t);
                self.flush_seek(true);
            }
            other => self.pressed = Some(other),
        }
        unsafe {
            SetCapture(self.hwnd);
        }
        self.invalidate();
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        if !self.tracking {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            self.tracking = unsafe { TrackMouseEvent(&mut track) }.is_ok();
        }
        if let Some(drag) = self.drag {
            let tl = self.layout().timeline;
            let t = self.x_to_time(&tl, x);
            match drag {
                Drag::Playhead => {
                    if self.playing && !self.scrubbing && t != self.position {
                        if let Some(player) = &mut self.player {
                            player.pause();
                        }
                        self.scrubbing = true;
                    }
                }
                Drag::Start => self.set_start(t),
                Drag::End => self.set_end(t),
            }
            let t = match drag {
                Drag::Playhead => t,
                Drag::Start => self.selection.0,
                Drag::End => self.selection.1,
            };
            if t != self.position {
                self.position = t;
                self.pending_seek = Some(t);
                self.flush_seek(false);
                self.invalidate();
            }
            return;
        }
        let hot = self.hit_test(x, y);
        if hot != self.hot {
            self.hot = hot;
            self.invalidate();
        }
    }

    fn on_mouse_up(&mut self, x: i32, y: i32) -> After {
        unsafe {
            let _ = ReleaseCapture();
        }
        if self.drag.take().is_some() {
            self.flush_seek(true);
            if std::mem::take(&mut self.scrubbing)
                && let Some(player) = &mut self.player
            {
                player.play();
            }
            self.invalidate();
            return After::Nothing;
        }
        let pressed = self.pressed.take();
        self.invalidate();
        match pressed {
            Some(hit) if self.hit_test(x, y) == Some(hit) => self.activate(hit),
            _ => After::Nothing,
        }
    }

    fn cursor(&self, x: i32, y: i32) -> PCWSTR {
        match self
            .drag
            .map(|_| None)
            .unwrap_or_else(|| self.hit_test(x, y))
        {
            _ if matches!(self.drag, Some(Drag::Start | Drag::End)) => IDC_SIZEWE,
            Some(Hit::StartHandle | Hit::EndHandle) => IDC_SIZEWE,
            Some(Hit::Timeline) => IDC_HAND,
            _ => IDC_ARROW,
        }
    }

    // --- layout --------------------------------------------------------------

    fn client(&self) -> RECT {
        let mut r = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
        r
    }

    fn layout(&self) -> Layout {
        let d = |v: i32| self.d(v);
        let client = self.client();
        let (w, h) = (client.right, client.bottom);
        let margin = d(MARGIN);
        // Everything but the gallery starts here.
        let left = d(SIDEBAR_W) + margin;
        let track_count = self.clip.as_ref().map_or(0, |c| c.tracks.len()) as i32;
        let mut buttons = Vec::new();
        let button = |hit, rect, label: &str, glyph, style, enabled| Button {
            hit,
            rect,
            label: label.to_string(),
            glyph,
            style,
            enabled,
        };

        // Header.
        let reveal_w = d(138);
        let open_w = d(96);
        let reveal = rect(w - margin - reveal_w, d(14), reveal_w, d(BUTTON_H));
        let open = rect(reveal.left - d(8) - open_w, d(14), open_w, d(BUTTON_H));
        let reveal_label = if self.last_export.is_empty() {
            "Show in folder"
        } else {
            "Show export"
        };
        buttons.push(button(
            Hit::Open,
            open,
            "Open...",
            Some(GLYPH_OPEN),
            Style::Normal,
            true,
        ));
        buttons.push(button(
            Hit::Reveal,
            reveal,
            reveal_label,
            Some(GLYPH_FOLDER),
            Style::Normal,
            true,
        ));
        let title = RECT {
            left,
            top: d(8),
            right: open.left - d(12),
            bottom: d(34),
        };
        let info = RECT {
            left,
            top: d(34),
            right: open.left - d(12),
            bottom: d(54),
        };

        // Footer and the card with the timeline.
        let footer = RECT {
            left: d(SIDEBAR_W),
            top: h - d(FOOTER_H),
            right: w,
            bottom: h,
        };
        let card_h = d(TRANSPORT_H + TIMELINE_H + 10) + track_count * d(TRACK_H);
        let card = RECT {
            left,
            top: footer.top - d(12) - card_h,
            right: w - margin,
            bottom: footer.top - d(12),
        };
        let video = RECT {
            left,
            top: d(HEADER_H),
            right: w - margin,
            bottom: (card.top - d(12)).max(d(HEADER_H) + d(40)),
        };

        // Transport row.
        let x0 = card.left + d(12);
        let x1 = card.right - d(12);
        let row_y = card.top + d(6);
        let mut x = x0;
        let play_glyph = if self.playing {
            GLYPH_PAUSE
        } else {
            GLYPH_PLAY
        };
        buttons.push(button(
            Hit::Play,
            rect(x, row_y, d(44), d(BUTTON_H)),
            "",
            Some(play_glyph),
            Style::Icon,
            true,
        ));
        x += d(50);
        buttons.push(button(
            Hit::FramePrev,
            rect(x, row_y, d(36), d(BUTTON_H)),
            "",
            Some(GLYPH_PREVIOUS),
            Style::Icon,
            true,
        ));
        x += d(40);
        buttons.push(button(
            Hit::FrameNext,
            rect(x, row_y, d(36), d(BUTTON_H)),
            "",
            Some(GLYPH_NEXT),
            Style::Icon,
            true,
        ));
        x += d(48);
        let time = rect(x, row_y, d(170), d(BUTTON_H));
        x += d(178);
        buttons.push(button(
            Hit::SetStart,
            rect(x, row_y, d(118), d(BUTTON_H)),
            "Set start   I",
            None,
            Style::Normal,
            true,
        ));
        x += d(126);
        buttons.push(button(
            Hit::SetEnd,
            rect(x, row_y, d(118), d(BUTTON_H)),
            "Set end   O",
            None,
            Style::Normal,
            true,
        ));
        x += d(130);
        let selection = RECT {
            left: x,
            top: row_y,
            right: x1,
            bottom: row_y + d(BUTTON_H),
        };

        // Timeline and tracks.
        let wave_left = x0 + d(LABEL_W);
        let tl_top = card.top + d(TRANSPORT_H + 4);
        let timeline = RECT {
            left: wave_left,
            top: tl_top,
            right: x1,
            bottom: tl_top + d(TIMELINE_H - 12),
        };
        let timeline_label = RECT {
            left: x0,
            top: timeline.top,
            right: wave_left - d(10),
            bottom: timeline.bottom,
        };
        let mut tracks = Vec::new();
        let mut y = card.top + d(TRANSPORT_H + TIMELINE_H);
        for _ in 0..track_count {
            let label = RECT {
                left: x0,
                top: y,
                right: wave_left - d(10),
                bottom: y + d(TRACK_H),
            };
            let wave = RECT {
                left: wave_left,
                top: y + d(3),
                right: x1,
                bottom: y + d(TRACK_H - 3),
            };
            tracks.push((label, wave));
            y += d(TRACK_H);
        }

        // Footer: format, merge, hint, export.
        let fy = footer.top + (d(FOOTER_H) - d(BUTTON_H)) / 2;
        let export_label = rect(left, fy, d(72), d(BUTTON_H));
        let mut x = export_label.right;
        let has_video = self.clip.as_ref().is_some_and(|c| c.media.video.is_some());
        for (i, format) in Format::ALL.into_iter().enumerate() {
            let style = Style::Segment {
                selected: format == self.format,
                first: i == 0,
                last: i + 1 == Format::ALL.len(),
            };
            let enabled = format != Format::Mp4 || has_video;
            buttons.push(button(
                Hit::Format(format),
                rect(x, fy, d(SEGMENT_W), d(BUTTON_H)),
                format.label(),
                None,
                style,
                enabled,
            ));
            x += d(SEGMENT_W) - 1;
        }
        x += d(18);
        if self.format != Format::Mp4 {
            buttons.push(button(
                Hit::Merge,
                rect(x, fy, d(150), d(BUTTON_H)),
                "Mix into one file",
                None,
                Style::Check(self.merge),
                true,
            ));
            x += d(162);
        }
        let export_w = d(124);
        let export = rect(w - margin - export_w, fy, export_w, d(BUTTON_H));
        let export_text = if self.busy { "Exporting..." } else { "Export" };
        buttons.push(button(
            Hit::Export,
            export,
            export_text,
            None,
            Style::Primary,
            !self.busy && self.clip.is_some(),
        ));
        let hint = RECT {
            left: x,
            top: footer.top,
            right: export.left - d(14),
            bottom: footer.bottom,
        };

        Layout {
            title,
            info,
            video,
            card,
            time,
            selection,
            timeline_label,
            timeline,
            tracks,
            footer,
            export_label,
            hint,
            buttons,
        }
    }

    fn layout_video(&self) {
        let r = self.layout().video;
        // Without video (no clip, or audio only) the window behind shows why.
        let show = self.clip.as_ref().is_some_and(|c| c.media.video.is_some());
        unsafe {
            let _ = ShowWindow(self.video, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
        unsafe {
            let _ = MoveWindow(
                self.video,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                true,
            );
        }
        if let Some(player) = &self.player {
            player.update();
        }
    }

    fn invalidate(&self) {
        // The video child is clipped out (WS_CLIPCHILDREN).
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    // --- painting ------------------------------------------------------------

    fn paint(&self, hdc: HDC) {
        let client = self.client();
        let layout = self.layout();
        let d = |v: i32| self.d(v);
        unsafe { SetBkMode(hdc, TRANSPARENT) };
        fill(hdc, client, BACKGROUND);
        self.paint_sidebar(hdc);

        // Header.
        if self.clip.is_none() {
            draw_text(
                hdc,
                layout.title,
                "No clip open",
                self.fonts.heading,
                TEXT,
                false,
            );
            draw_text(
                hdc,
                layout.info,
                "Pick a clip on the left, or open one",
                self.fonts.small,
                TEXT_SECONDARY,
                false,
            );
        }
        if let Some(clip) = &self.clip {
            let name = clip
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            draw_text(hdc, layout.title, &name, self.fonts.heading, TEXT, false);
            draw_text(
                hdc,
                layout.info,
                &clip.info,
                self.fonts.small,
                TEXT_SECONDARY,
                false,
            );
        }

        // Behind the video window (seen only while it resizes) and audio-only files.
        fill(hdc, layout.video, PREVIEW_BG);
        let empty = match &self.clip {
            Some(clip) if clip.media.video.is_none() => Some("No video in this file"),
            Some(_) => None,
            None if self.entries.is_empty() => Some("No clips in this folder yet"),
            None => Some("Pick a clip on the left"),
        };
        if let Some(text) = empty {
            draw_label(hdc, layout.video, text, self.fonts.body, PREVIEW_TEXT);
        }

        // Card.
        round_rect(hdc, layout.card, d(10), CARD, Some(CARD_BORDER));
        let time_text = format!(
            "{}  /  {}",
            format_time(self.position),
            format_time(self.duration())
        );
        draw_text(
            hdc,
            layout.time,
            &time_text,
            self.fonts.section,
            TEXT,
            false,
        );
        let (start, end) = self.selection;
        let selection_text = format!(
            "{} – {}   ({})",
            format_time(start),
            format_time(end),
            format_seconds(end - start)
        );
        draw_text(
            hdc,
            layout.selection,
            &selection_text,
            self.fonts.body,
            TEXT_SECONDARY,
            true,
        );

        self.paint_timeline(hdc, &layout);

        // Footer.
        fill(hdc, layout.footer, CARD);
        fill(
            hdc,
            RECT {
                bottom: layout.footer.top + 1,
                ..layout.footer
            },
            CARD_BORDER,
        );
        draw_text(
            hdc,
            layout.export_label,
            "Export as",
            self.fonts.body,
            TEXT_SECONDARY,
            false,
        );
        let (hint, color) = match &self.status {
            Some(status) => (
                status.text.clone(),
                if status.error { DANGER } else { ACCENT_TEXT },
            ),
            None => (self.hint(), TEXT_SECONDARY),
        };
        draw_text(hdc, layout.hint, &hint, self.fonts.small, color, false);

        for button in &layout.buttons {
            self.paint_button(hdc, button);
        }
    }

    fn hint(&self) -> String {
        let checked = self
            .clip
            .as_ref()
            .map_or(0, |c| c.tracks.iter().filter(|t| t.enabled).count());
        let merged = self.merge && checked > 1;
        match (self.format, merged) {
            (Format::Mp4, _) => {
                "Video and the checked tracks, exact cut without re-encoding".into()
            }
            (Format::M4a, false) => "Each checked track as AAC, copied without loss".into(),
            (Format::M4a, true) => "The checked tracks mixed into one AAC file".into(),
            (Format::Mp3, false) => "Each checked track as MP3 (320 kbps)".into(),
            (Format::Mp3, true) => "The checked tracks mixed into one MP3 (320 kbps)".into(),
            (Format::Wav, false) => "Each checked track as uncompressed WAV".into(),
            (Format::Wav, true) => "The checked tracks mixed into one WAV".into(),
        }
    }

    fn paint_timeline(&self, hdc: HDC, layout: &Layout) {
        let d = |v: i32| self.d(v);
        let tl = layout.timeline;
        let duration = self.duration();
        let start_x = self.time_to_x(&tl, self.selection.0);
        let end_x = self.time_to_x(&tl, self.selection.1);

        // Bar: the selection is highlighted, the rest is dimmed.
        draw_text(
            hdc,
            layout.timeline_label,
            "Selection",
            self.fonts.section,
            TEXT,
            false,
        );
        round_rect(hdc, tl, d(6), ROW, Some(CARD_BORDER));
        let sel = RECT {
            left: start_x,
            top: tl.top + 1,
            right: end_x,
            bottom: tl.bottom - 1,
        };
        fill(hdc, sel, NAV_SELECTED);

        // Ruler: a tick every few seconds, at least 70 px apart.
        if duration > 0 {
            let width = (tl.right - tl.left).max(1) as f64;
            let seconds = duration as f64 / TICKS_PER_SECOND as f64;
            let step = [1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0]
                .into_iter()
                .find(|s| s * width / seconds >= f64::from(d(70)))
                .unwrap_or(1200.0);
            let mut s = step;
            // No label right at the end, under the end handle.
            while s < seconds && (seconds - s) / seconds * width >= f64::from(d(36)) {
                let x = tl.left + (s / seconds * width) as i32;
                fill(hdc, rect(x, tl.bottom - d(6), 1, d(5)), TEXT_SECONDARY);
                let label = rect(x + d(3), tl.top, d(60), tl.bottom - tl.top - d(2));
                draw_text(
                    hdc,
                    label,
                    &format_short(s),
                    self.fonts.small,
                    TEXT_SECONDARY,
                    false,
                );
                s += step;
            }
        }

        // Tracks.
        if let Some(clip) = &self.clip {
            for (i, ((label, wave), track)) in layout.tracks.iter().zip(&clip.tracks).enumerate() {
                let hot = self.hot == Some(Hit::Track(i));
                if hot {
                    round_rect(hdc, *label, d(6), NAV_HOVER, None);
                }
                let box_size = d(16);
                let check = rect(
                    label.left + d(6),
                    (label.top + label.bottom - box_size) / 2,
                    box_size,
                    box_size,
                );
                if track.enabled {
                    round_rect(hdc, check, d(4), ACCENT, None);
                    draw_label(hdc, check, GLYPH_CHECK, self.fonts.icon, ON_ACCENT);
                } else {
                    round_rect(hdc, check, d(4), CARD, Some(TOGGLE_OFF_BORDER));
                }
                let name_rect = RECT {
                    left: check.right + d(8),
                    ..*label
                };
                let name = if i < 9 {
                    format!("{}  ·  {}", i + 1, track.name)
                } else {
                    track.name.clone()
                };
                let color = if track.enabled { TEXT } else { TEXT_SECONDARY };
                draw_text(hdc, name_rect, &name, self.fonts.body, color, false);

                fill(hdc, *wave, ROW);
                let sel = RECT {
                    left: start_x.max(wave.left),
                    right: end_x.min(wave.right),
                    ..*wave
                };
                fill(hdc, sel, NAV_SELECTED);
                let color = if track.enabled {
                    ACCENT
                } else {
                    TOGGLE_OFF_BORDER
                };
                paint_wave(hdc, *wave, &track.peaks, color);
            }
        }

        // Handles.
        let bottom = layout.tracks.last().map_or(tl.bottom, |(_, w)| w.bottom);
        for (x, which) in [(start_x, Hit::StartHandle), (end_x, Hit::EndHandle)] {
            let active = self.hot == Some(which)
                || matches!(
                    (self.drag, which),
                    (Some(Drag::Start), Hit::StartHandle) | (Some(Drag::End), Hit::EndHandle)
                );
            let width = d(if active { 4 } else { 3 });
            fill(
                hdc,
                rect(x - width / 2, tl.top, width, bottom - tl.top),
                ACCENT,
            );
            let grip = rect(x - d(5), tl.top + d(4), d(10), tl.bottom - tl.top - d(8));
            round_rect(hdc, grip, d(4), ACCENT, None);
        }

        // Playhead.
        let px = self.time_to_x(&tl, self.position);
        fill(
            hdc,
            rect(px - d(1), tl.top - d(4), d(2), bottom - tl.top + d(4)),
            TEXT,
        );
        fill(hdc, rect(px - d(5), tl.top - d(6), d(10), d(4)), TEXT);
    }

    fn paint_button(&self, hdc: HDC, b: &Button) {
        let d = |v: i32| self.d(v);
        let hot = self.hot == Some(b.hit) && b.enabled;
        let pressed = self.pressed == Some(b.hit) && hot;
        match b.style {
            Style::Check(checked) => {
                if hot {
                    round_rect(hdc, b.rect, d(6), NAV_HOVER, None);
                }
                let size = d(16);
                let check = rect(
                    b.rect.left + d(6),
                    (b.rect.top + b.rect.bottom - size) / 2,
                    size,
                    size,
                );
                if checked {
                    round_rect(hdc, check, d(4), ACCENT, None);
                    draw_label(hdc, check, GLYPH_CHECK, self.fonts.icon, ON_ACCENT);
                } else {
                    round_rect(hdc, check, d(4), CARD, Some(TOGGLE_OFF_BORDER));
                }
                let text = RECT {
                    left: check.right + d(8),
                    ..b.rect
                };
                draw_text(hdc, text, &b.label, self.fonts.body, TEXT, false);
                return;
            }
            Style::Segment {
                selected,
                first,
                last,
            } => {
                let (background, text) = if selected {
                    (ACCENT, ON_ACCENT)
                } else if !b.enabled {
                    (ROW, TEXT_SECONDARY)
                } else if hot {
                    (NAV_HOVER, TEXT)
                } else {
                    (ROW, TEXT)
                };
                let border = if selected { ACCENT } else { CARD_BORDER };
                round_rect(hdc, b.rect, d(8), background, Some(border));
                // Square the inner corners so the segments join.
                let r = b.rect;
                if !first {
                    fill(
                        hdc,
                        RECT {
                            left: r.left + 1,
                            right: r.left + d(8),
                            top: r.top + 1,
                            bottom: r.bottom - 1,
                        },
                        background,
                    );
                }
                if !last {
                    fill(
                        hdc,
                        RECT {
                            left: r.right - d(8),
                            right: r.right - 1,
                            top: r.top + 1,
                            bottom: r.bottom - 1,
                        },
                        background,
                    );
                    fill(
                        hdc,
                        RECT {
                            left: r.right - 1,
                            right: r.right,
                            ..r
                        },
                        border,
                    );
                }
                fill(
                    hdc,
                    RECT {
                        bottom: r.top + 1,
                        ..r
                    },
                    border,
                );
                fill(
                    hdc,
                    RECT {
                        top: r.bottom - 1,
                        ..r
                    },
                    border,
                );
                draw_label(hdc, r, &b.label, self.fonts.section, text);
                return;
            }
            _ => {}
        }
        let primary = b.style == Style::Primary;
        let (background, border, text) = if !b.enabled {
            (ROW, CARD_BORDER, TEXT_SECONDARY)
        } else if primary {
            let fill = if pressed { ACCENT_TEXT } else { ACCENT };
            (fill, fill, ON_ACCENT)
        } else if pressed {
            (BUTTON_PRESSED, ACCENT, TEXT)
        } else if hot {
            (NAV_HOVER, BUTTON_HOVER_BORDER, TEXT)
        } else {
            (ROW, CARD_BORDER, TEXT)
        };
        round_rect(hdc, b.rect, d(8), background, Some(border));
        match (b.glyph, b.label.is_empty()) {
            (Some(glyph), true) => {
                draw_label(hdc, b.rect, glyph, self.fonts.icon_large, text);
            }
            (Some(glyph), false) => {
                let gap = d(8);
                let glyph_w = text_width(hdc, glyph, self.fonts.icon);
                let label_w = text_width(hdc, &b.label, self.fonts.body);
                let left = (b.rect.left + b.rect.right - glyph_w - gap - label_w) / 2;
                draw_text(
                    hdc,
                    RECT {
                        left,
                        right: left + glyph_w,
                        ..b.rect
                    },
                    glyph,
                    self.fonts.icon,
                    text,
                    false,
                );
                let lx = left + glyph_w + gap;
                draw_text(
                    hdc,
                    RECT {
                        left: lx,
                        right: b.rect.right,
                        ..b.rect
                    },
                    &b.label,
                    self.fonts.body,
                    text,
                    false,
                );
            }
            (None, _) => draw_label(hdc, b.rect, &b.label, self.fonts.body, text),
        }
    }
}

// ---------------------------------------------------------------------------
// Gallery

impl Editor {
    fn current_index(&self) -> Option<usize> {
        let clip = self.clip.as_ref()?;
        self.entries
            .iter()
            .position(|e| same_path(&e.path, &clip.path))
    }

    /// Reads the clips folder again and asks for the details of new files.
    fn rescan(&mut self) {
        self.last_scan = Instant::now();
        let entries = library::scan(&self.library_dir);
        if entries == self.entries {
            return;
        }
        self.thumbs.retain(|path, thumb| {
            let keep = entries
                .iter()
                .any(|e| &e.path == path && e.modified == thumb.modified);
            if !keep && let Some(bitmap) = thumb.bitmap {
                library::delete_bitmap(bitmap);
            }
            keep
        });
        self.requested
            .retain(|path, _| entries.iter().any(|e| &e.path == path));
        if let Some(rename) = &self.rename
            && !entries.iter().any(|e| e.path == rename.path)
        {
            self.finish_rename(false);
        }
        self.entries = entries;
        self.scroll = self.scroll.clamp(0, self.max_scroll());
        self.request_details();
        self.invalidate();
    }

    /// Thumbnails and durations come from the Windows shell, on a worker
    /// thread, newest first.
    fn request_details(&mut self) {
        let wanted: Vec<(PathBuf, SystemTime, bool)> = self
            .entries
            .iter()
            .filter(|e| {
                !self
                    .thumbs
                    .get(&e.path)
                    .is_some_and(|t| t.modified == e.modified)
            })
            .filter(|e| self.requested.get(&e.path) != Some(&e.modified))
            .map(|e| (e.path.clone(), e.modified, e.has_video()))
            .collect();
        if wanted.is_empty() {
            return;
        }
        for (path, modified, _) in &wanted {
            self.requested.insert(path.clone(), *modified);
        }
        let size = (self.d(THUMB_W), self.d(THUMB_H));
        let tx = self.events_tx.clone();
        let hwnd = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("editor-thumbs".into())
            .spawn(move || {
                let _com = ComGuard::sta();
                for (path, modified, video) in wanted {
                    let details = library::details(&path, video, size);
                    let event = Event::Details {
                        path,
                        modified,
                        bitmap: details.thumbnail.map_or(0, |b| b.0 as isize),
                        duration: details.duration,
                    };
                    if tx.send(event).is_err() {
                        // The editor is gone.
                        if let Some(bitmap) = details.thumbnail {
                            library::delete_bitmap(bitmap);
                        }
                        return;
                    }
                    post_event(hwnd);
                }
            });
        if let Err(e) = spawned {
            log_warn!("cannot start the thumbnail thread: {e}");
        }
    }

    fn set_details(
        &mut self,
        path: PathBuf,
        modified: SystemTime,
        bitmap: isize,
        duration: Option<i64>,
    ) {
        let bitmap = (bitmap != 0).then_some(HBITMAP(bitmap as _));
        let listed = self
            .entries
            .iter()
            .any(|e| e.path == path && e.modified == modified);
        if !listed {
            if let Some(bitmap) = bitmap {
                library::delete_bitmap(bitmap);
            }
            return;
        }
        let thumb = Thumb {
            modified,
            bitmap,
            duration,
        };
        if let Some(old) = self.thumbs.insert(path, thumb)
            && let Some(bitmap) = old.bitmap
        {
            library::delete_bitmap(bitmap);
        }
    }

    /// Frees the GDI objects of the gallery (the window is closing).
    fn release_gdi(&mut self) {
        for (_, thumb) in self.thumbs.drain() {
            if let Some(bitmap) = thumb.bitmap {
                library::delete_bitmap(bitmap);
            }
        }
        while let Ok(event) = self.events_rx.try_recv() {
            if let Event::Details { bitmap, .. } = event
                && bitmap != 0
            {
                library::delete_bitmap(HBITMAP(bitmap as _));
            }
        }
        if let Some(brush) = self.edit_brush.take() {
            let _ = unsafe { DeleteObject(brush.into()) };
        }
    }

    // --- geometry ------------------------------------------------------------

    fn list_rect(&self) -> RECT {
        RECT {
            left: 0,
            top: self.d(HEADER_H),
            right: self.d(SIDEBAR_W),
            bottom: self.client().bottom,
        }
    }

    fn item_rect(&self, i: usize) -> RECT {
        let list = self.list_rect();
        let top = list.top + i as i32 * self.d(ITEM_H) - self.scroll;
        RECT {
            left: list.left + self.d(8),
            top,
            right: list.right - self.d(10),
            bottom: top + self.d(ITEM_H) - self.d(4),
        }
    }

    /// Thumbnail, name and details line of an item.
    fn item_parts(&self, r: RECT) -> (RECT, RECT, RECT) {
        let d = |v: i32| self.d(v);
        let thumb = rect(
            r.left + d(6),
            (r.top + r.bottom - d(THUMB_H)) / 2,
            d(THUMB_W),
            d(THUMB_H),
        );
        let name = RECT {
            left: thumb.right + d(10),
            top: r.top + d(11),
            right: r.right - d(6),
            bottom: r.top + d(34),
        };
        let detail = RECT {
            top: name.bottom,
            bottom: name.bottom + d(20),
            ..name
        };
        (thumb, name, detail)
    }

    fn max_scroll(&self) -> i32 {
        let list = self.list_rect();
        let content = self.entries.len() as i32 * self.d(ITEM_H) + self.d(8);
        (content - (list.bottom - list.top)).max(0)
    }

    fn item_at(&self, x: i32, y: i32) -> Option<usize> {
        let list = self.list_rect();
        if y < list.top || y >= list.bottom {
            return None;
        }
        let i = ((y - list.top + self.scroll) / self.d(ITEM_H)) as usize;
        if i >= self.entries.len() {
            return None;
        }
        let r = self.item_rect(i);
        (x >= r.left && x < r.right && y >= r.top && y < r.bottom).then_some(i)
    }

    fn ensure_visible(&mut self, i: usize) {
        let list = self.list_rect();
        let r = self.item_rect(i);
        if r.top < list.top {
            self.scroll -= list.top - r.top + self.d(4);
        } else if r.bottom > list.bottom {
            self.scroll += r.bottom - list.bottom + self.d(4);
        }
        self.scroll = self.scroll.clamp(0, self.max_scroll());
    }

    fn scroll_by(&mut self, delta: i32) {
        if self.rename.is_some() {
            return;
        }
        let scroll = (self.scroll + delta).clamp(0, self.max_scroll());
        if scroll != self.scroll {
            self.scroll = scroll;
            self.hot = None;
            self.invalidate();
        }
    }

    // --- actions -------------------------------------------------------------

    /// Opens an entry: clips in the editor, other audio in the default player.
    fn select_entry(&mut self, i: usize) {
        let Some(entry) = self.entries.get(i).cloned() else {
            return;
        };
        if self.current_index() == Some(i) {
            return;
        }
        if !entry.editable() {
            util::open_path(&entry.path);
            self.status = Some(Status {
                text: format!("Opened {} in the default player", entry.name),
                error: false,
            });
            self.invalidate();
            return;
        }
        if let Err(e) = self.load(&entry.path) {
            log_warn!("editor cannot open {}: {e:#}", entry.path.display());
            self.status = Some(Status {
                text: format!("Cannot open {}: {e:#}", entry.name),
                error: true,
            });
            self.invalidate();
        }
    }

    fn open_entry(&mut self, path: &Path) {
        if let Some(i) = self.entries.iter().position(|e| e.path == path) {
            self.select_entry(i);
        }
    }

    /// The next (`dir` 1, older) or previous (-1) clip the editor can open.
    fn step_clip(&mut self, dir: i32) {
        let n = self.entries.len() as i32;
        let mut i = match self.current_index() {
            Some(i) => i as i32 + dir,
            None if dir > 0 => 0,
            None => n - 1,
        };
        while (0..n).contains(&i) {
            if self.entries[i as usize].editable() {
                self.select_entry(i as usize);
                return;
            }
            i += dir;
        }
    }

    fn clear_clip(&mut self) {
        self.player = None;
        self.clip = None;
        self.playing = false;
        self.position = 0;
        self.selection = (0, 0);
        self.last_export.clear();
        self.pending_seek = None;
        self.load_id += 1;
        util::set_window_text(self.hwnd, "Clipin Editor");
        self.layout_video();
        self.invalidate();
    }

    /// Before deleting `path`: lets go of it if it is open (the preview
    /// keeps the file open). Returns its place in the list.
    fn release_file(&mut self, path: &Path) -> Option<usize> {
        if self.clip.as_ref().is_some_and(|c| same_path(&c.path, path)) {
            self.playing = false;
            self.player = None;
        }
        self.entries.iter().position(|e| same_path(&e.path, path))
    }

    fn after_delete(&mut self, path: &Path, index: Option<usize>, result: Result<()>) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let current = self.clip.as_ref().is_some_and(|c| same_path(&c.path, path));
        match result {
            Ok(()) => {
                log_info!("editor moved {} to the Recycle Bin", path.display());
                self.last_export.retain(|p| !same_path(p, path));
                self.rescan();
                if current {
                    // The next clip down the list takes its place, else the one above.
                    let i = index.unwrap_or(0).min(self.entries.len());
                    let next = (i..self.entries.len())
                        .chain((0..i).rev())
                        .find(|&j| self.entries[j].editable())
                        .map(|j| self.entries[j].path.clone());
                    match next {
                        Some(next) if self.load(&next).is_ok() => {}
                        _ => self.clear_clip(),
                    }
                }
                self.status = Some(Status {
                    text: format!("Moved {name} to the Recycle Bin"),
                    error: false,
                });
            }
            Err(e) => {
                log_warn!("cannot delete {}: {e:#}", path.display());
                if current {
                    let position = self.position;
                    self.start_player();
                    self.seek(position);
                }
                self.status = Some(Status {
                    text: format!("Cannot delete {name}: {e:#}"),
                    error: true,
                });
            }
        }
        self.invalidate();
    }

    /// Puts an edit box over the name of `path` in the list.
    fn begin_rename(&mut self, path: &Path) {
        if self.rename.is_some() {
            return;
        }
        let Some(i) = self.entries.iter().position(|e| same_path(&e.path, path)) else {
            return;
        };
        self.ensure_visible(i);
        let (_, name, _) = self.item_parts(self.item_rect(i));
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Ok(instance) = (unsafe { GetModuleHandleW(None) }) else {
            return;
        };
        let edit = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                &HSTRING::from(stem),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                name.left - self.d(3),
                name.top,
                name.right - name.left + self.d(3),
                name.bottom - name.top,
                Some(self.hwnd),
                None,
                Some(instance.into()),
                None,
            )
        };
        let edit = match edit {
            Ok(edit) => edit,
            Err(e) => {
                log_warn!("cannot create the rename box: {e}");
                return;
            }
        };
        util::set_font(edit, self.fonts.body);
        if self.edit_brush.is_none() {
            self.edit_brush = Some(unsafe { CreateSolidBrush(COLORREF(tone(ROW))) });
        }
        self.rename = Some(Rename {
            path: self.entries[i].path.clone(),
            edit,
        });
        unsafe {
            let _ = SetWindowSubclass(edit, Some(rename_proc), 1, 0);
            SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
            let _ = SetFocus(Some(edit));
        }
        self.invalidate();
    }

    /// The rename box closed: Enter or leaving it keeps the name, Esc does not.
    fn finish_rename(&mut self, commit: bool) {
        let Some(rename) = self.rename.take() else {
            return;
        };
        let text = util::window_text(rename.edit);
        unsafe {
            let _ = DestroyWindow(rename.edit);
            let _ = SetFocus(Some(self.hwnd));
        }
        self.invalidate();
        let unchanged = rename
            .path
            .file_stem()
            .is_some_and(|s| s.to_string_lossy() == text.trim());
        if !commit || unchanged {
            return;
        }
        let current = self
            .clip
            .as_ref()
            .is_some_and(|c| same_path(&c.path, &rename.path));
        let (position, playing) = (self.position, self.playing);
        if current {
            // The preview keeps the file open.
            self.player = None;
            self.playing = false;
        }
        match library::rename(&rename.path, &text) {
            Ok(renamed) => {
                let name = renamed
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                log_info!("editor renamed {} to {name}", rename.path.display());
                if current && let Some(clip) = &mut self.clip {
                    clip.path = renamed.clone();
                    util::set_window_text(self.hwnd, &format!("{name} - Clipin Editor"));
                }
                for export in &mut self.last_export {
                    if same_path(export, &rename.path) {
                        *export = renamed.clone();
                    }
                }
                self.status = Some(Status {
                    text: format!("Renamed to {name}"),
                    error: false,
                });
                self.rescan();
            }
            Err(e) => {
                self.status = Some(Status {
                    text: format!("Cannot rename: {e:#}"),
                    error: true,
                });
            }
        }
        if current {
            self.start_player();
            self.seek(position);
            if playing {
                self.toggle_play();
            }
        }
        self.invalidate();
    }

    // --- painting ------------------------------------------------------------

    fn paint_sidebar(&self, hdc: HDC) {
        let d = |v: i32| self.d(v);
        let client = self.client();
        let side = RECT {
            left: 0,
            top: 0,
            right: d(SIDEBAR_W),
            bottom: client.bottom,
        };
        fill(hdc, side, CARD);
        fill(
            hdc,
            RECT {
                left: side.right - 1,
                ..side
            },
            CARD_BORDER,
        );
        let margin = d(MARGIN);
        let header = RECT {
            left: margin,
            top: d(8),
            right: side.right - margin,
            bottom: d(34),
        };
        draw_text(hdc, header, "Clips", self.fonts.heading, TEXT, false);
        let count = match self.entries.len() {
            1 => "1 file".to_string(),
            n => format!("{n} files"),
        };
        let folder = self
            .library_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.library_dir.display().to_string());
        draw_text(
            hdc,
            RECT {
                top: d(34),
                bottom: d(54),
                ..header
            },
            &format!("{count}  ·  {folder}"),
            self.fonts.small,
            TEXT_SECONDARY,
            false,
        );

        let list = self.list_rect();
        unsafe {
            IntersectClipRect(hdc, list.left, list.top, list.right - 1, list.bottom);
        }
        let current = self.current_index();
        for (i, entry) in self.entries.iter().enumerate() {
            let r = self.item_rect(i);
            if r.bottom <= list.top || r.top >= list.bottom {
                continue;
            }
            let selected = current == Some(i);
            if selected {
                round_rect(hdc, r, d(8), NAV_SELECTED, None);
            } else if self.hot == Some(Hit::Item(i)) {
                round_rect(hdc, r, d(8), NAV_HOVER, None);
            }
            let (thumb_rect, name_rect, detail_rect) = self.item_parts(r);
            round_rect(hdc, thumb_rect, d(6), PREVIEW_BG, None);
            let thumb = self.thumbs.get(&entry.path);
            match thumb.and_then(|t| t.bitmap) {
                Some(bitmap) => paint_bitmap(hdc, thumb_rect, bitmap),
                None => {
                    let glyph = if entry.has_video() {
                        GLYPH_VIDEO
                    } else {
                        GLYPH_AUDIO
                    };
                    draw_label(hdc, thumb_rect, glyph, self.fonts.icon_large, PREVIEW_TEXT);
                }
            }
            let renaming = self.rename.as_ref().is_some_and(|r| r.path == entry.path);
            if !renaming {
                let font = self.fonts.body;
                let stem = entry.path.file_stem().map(|s| s.to_string_lossy());
                let name = stem.as_deref().unwrap_or(&entry.name);
                draw_text(hdc, name_rect, name, font, TEXT, false);
            }
            let mut detail = Vec::new();
            if let Some(duration) = thumb.and_then(|t| t.duration) {
                detail.push(format_short(duration as f64 / TICKS_PER_SECOND as f64));
            }
            detail.push(format_size(entry.size));
            detail.push(entry.extension.to_uppercase());
            draw_text(
                hdc,
                detail_rect,
                &detail.join("  ·  "),
                self.fonts.small,
                TEXT_SECONDARY,
                false,
            );
        }
        if self.entries.is_empty() {
            let r = RECT {
                bottom: list.top + d(60),
                ..list
            };
            draw_label(hdc, r, "No clips yet", self.fonts.body, TEXT_SECONDARY);
        }
        unsafe {
            SelectClipRgn(hdc, None);
        }

        // Where the list is scrolled to.
        let max = self.max_scroll();
        if max > 0 {
            let view = list.bottom - list.top;
            let height = (view * view / (view + max)).max(d(24));
            let y = list.top + (view - height) * self.scroll / max;
            round_rect(
                hdc,
                rect(side.right - d(7), y, d(3), height),
                d(2),
                TOGGLE_OFF_BORDER,
                None,
            );
        }
    }
}

/// Draws `bitmap` centered in `area`, cropped to it.
fn paint_bitmap(hdc: HDC, area: RECT, bitmap: HBITMAP) {
    let mut info = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            bitmap.into(),
            size_of::<BITMAP>() as i32,
            Some(&mut info as *mut BITMAP as *mut _),
        )
    };
    if got == 0 {
        return;
    }
    let (w, h) = (info.bmWidth, info.bmHeight.abs());
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    let (cw, ch) = (w.min(aw), h.min(ah));
    unsafe {
        let memory = CreateCompatibleDC(Some(hdc));
        let old = SelectObject(memory, bitmap.into());
        let _ = BitBlt(
            hdc,
            area.left + (aw - cw) / 2,
            area.top + (ah - ch) / 2,
            cw,
            ch,
            Some(memory),
            (w - cw) / 2,
            (h - ch) / 2,
            SRCCOPY,
        );
        SelectObject(memory, old);
        let _ = DeleteDC(memory);
    }
}

/// Whether two paths name the same file (Windows ignores case).
fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
}

fn format_size(bytes: u64) -> String {
    if bytes < 1_000_000 {
        format!("{} KB", bytes.div_ceil(1000))
    } else {
        format!("{:.1} MB", bytes as f64 / 1e6)
    }
}

/// Moves `path` to the Recycle Bin (outside the state borrow: the shell
/// may pump messages).
fn delete_entry(hwnd: HWND, path: &Path) {
    let Some(index) = with_state(|e| e.release_file(path)) else {
        return;
    };
    let result = library::recycle(hwnd, path);
    with_state(|e| e.after_delete(path, index, result));
}

/// The context menu of a gallery entry.
fn entry_menu(hwnd: HWND, path: &Path, x: i32, y: i32) {
    const OPEN: usize = 1;
    const RENAME: usize = 2;
    const REVEAL: usize = 3;
    const DELETE: usize = 4;
    let editable = with_state(|e| {
        e.entries
            .iter()
            .find(|entry| entry.path == path)
            .map(Entry::editable)
    })
    .flatten();
    let Some(editable) = editable else { return };
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let command = unsafe {
        let open = if editable { w!("Edit") } else { w!("Play") };
        let _ = AppendMenuW(menu, MF_STRING, OPEN, open);
        let _ = AppendMenuW(menu, MF_STRING, RENAME, w!("Rename"));
        let _ = AppendMenuW(menu, MF_STRING, REVEAL, w!("Show in folder"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, DELETE, w!("Move to Recycle Bin"));
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            x,
            y,
            None,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        command.0 as usize
    };
    match command {
        OPEN => {
            with_state(|e| e.open_entry(path));
        }
        RENAME => {
            with_state(|e| e.begin_rename(path));
        }
        REVEAL => util::reveal_file(path),
        DELETE => delete_entry(hwnd, path),
        _ => {}
    }
}

/// The rename box: Enter keeps the name, Esc cancels, leaving it keeps it.
/// It only posts to the editor, whose state may be in use right now.
unsafe extern "system" fn rename_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let notify = |commit: bool| unsafe {
        if let Ok(parent) = GetParent(hwnd) {
            let _ = PostMessageW(
                Some(parent),
                WM_APP_RENAME,
                WPARAM(usize::from(commit)),
                LPARAM(0),
            );
        }
    };
    match msg {
        WM_KEYDOWN if wparam.0 == usize::from(VK_RETURN.0) => {
            notify(true);
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == usize::from(VK_ESCAPE.0) => {
            notify(false);
            LRESULT(0)
        }
        // No beep for Enter and Esc.
        WM_CHAR if wparam.0 == 0x0d || wparam.0 == 0x1b => LRESULT(0),
        WM_KILLFOCUS => {
            notify(true);
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_NCDESTROY => unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(rename_proc), 1);
            DefSubclassProc(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

/// Draws peaks (0..1 over the whole clip) as a mirrored waveform.
fn paint_wave(hdc: HDC, r: RECT, peaks: &[f32], color: u32) {
    let width = (r.right - r.left).max(1) as usize;
    let mid = (r.top + r.bottom) / 2;
    let half = ((r.bottom - r.top) / 2 - 1).max(1) as f32;
    let brush: HBRUSH = unsafe { CreateSolidBrush(COLORREF(tone(color))) };
    if peaks.is_empty() {
        unsafe { FillRect(hdc, &rect(r.left, mid, r.right - r.left, 1), brush) };
    } else {
        for column in 0..width {
            let a = column * peaks.len() / width;
            let b = ((column + 1) * peaks.len() / width)
                .max(a + 1)
                .min(peaks.len());
            let peak = peaks[a..b].iter().copied().fold(0.0f32, f32::max);
            let h = (peak * half).round().max(1.0) as i32;
            let x = r.left + column as i32;
            unsafe { FillRect(hdc, &rect(x, mid - h, 1, 2 * h), brush) };
        }
    }
    let _ = unsafe { DeleteObject(brush.into()) };
}

/// Peak level per bucket for every audio track, 0..1.
fn waveforms(media: &Media) -> Vec<Vec<f32>> {
    let _com = ComGuard::mta();
    let _mf = MfGuard::start();
    let duration = media.duration.max(1);
    media
        .audio
        .iter()
        .map(|(info, packets)| {
            let pcm = match crate::audio::convert::decode_aac(info, packets) {
                Ok(pcm) => pcm,
                Err(e) => {
                    log_warn!("waveform of \"{}\": {e:#}", info.name);
                    return vec![0.0; WAVE_BUCKETS];
                }
            };
            let mut peaks = vec![0.0f32; WAVE_BUCKETS];
            let channels = usize::from(pcm.channels.max(1));
            let rate = i64::from(pcm.sample_rate.max(1));
            for (i, frame) in pcm.samples.chunks_exact(channels).enumerate() {
                let t = pcm.start + i as i64 * TICKS_PER_SECOND / rate;
                if t < 0 || t >= duration {
                    continue;
                }
                let bucket = (i128::from(t) * WAVE_BUCKETS as i128 / i128::from(duration)) as usize;
                let level = frame
                    .iter()
                    .map(|&s| (f32::from(s) / 32768.0).abs())
                    .fold(0.0f32, f32::max);
                if let Some(slot) = peaks.get_mut(bucket) {
                    *slot = slot.max(level);
                }
            }
            // Scale to the loudest moment of the track (square root, so
            // quiet parts stay visible). Near-silent tracks stay flat.
            let max = peaks.iter().copied().fold(0.0f32, f32::max);
            let gain = if max > 0.003 { 1.0 / max } else { 0.0 };
            for p in &mut peaks {
                *p = (*p * gain).sqrt().min(1.0);
            }
            peaks
        })
        .collect()
}

fn post_event(hwnd: isize) {
    let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_APP_EVENT, WPARAM(0), LPARAM(0)) };
}

/// `m:ss.mmm`.
fn format_time(t: i64) -> String {
    let ms = (t.max(0) + 5_000) / 10_000;
    let (minutes, seconds, millis) = (ms / 60_000, ms / 1000 % 60, ms % 1000);
    if minutes >= 60 {
        format!(
            "{}:{:02}:{seconds:02}.{millis:03}",
            minutes / 60,
            minutes % 60
        )
    } else {
        format!("{minutes}:{seconds:02}.{millis:03}")
    }
}

fn format_seconds(t: i64) -> String {
    format!("{:.3} s", t.max(0) as f64 / TICKS_PER_SECOND as f64)
}

fn format_short(seconds: f64) -> String {
    let s = seconds.round() as i64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Asks for a clip to open.
fn pick_clip(owner: HWND, folder: Option<&Path>) -> Result<Option<PathBuf>> {
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
            .context("cannot create the file picker")?;
    unsafe {
        let options = dialog.GetOptions()?;
        dialog.SetOptions(options | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM)?;
        let filters = [
            COMDLG_FILTERSPEC {
                pszName: w!("Clips (*.mp4, *.m4a)"),
                pszSpec: w!("*.mp4;*.m4a"),
            },
            COMDLG_FILTERSPEC {
                pszName: w!("All files"),
                pszSpec: w!("*.*"),
            },
        ];
        dialog.SetFileTypes(&filters)?;
        if let Some(folder) = folder
            && let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                &HSTRING::from(folder.as_os_str()),
                None,
            )
        {
            let _ = dialog.SetFolder(&item);
        }
        if dialog.Show(Some(owner)).is_err() {
            return Ok(None);
        }
        let item = dialog.GetResult()?;
        let path = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0 as *const _));
        Ok(Some(PathBuf::from(text?)))
    }
}

/// The audio tracks the preview plays, to sound like the export: the "Mix"
/// track alone when it is checked (it already holds the other sources), or
/// else every checked track together.
fn preview_tracks(tracks: &[Track]) -> Vec<usize> {
    let checked = tracks.iter().enumerate().filter(|(_, t)| t.enabled);
    if let Some((i, _)) = checked.clone().find(|(_, t)| t.name == MIX_TRACK) {
        return vec![i];
    }
    checked.map(|(i, _)| i).collect()
}

// ---------------------------------------------------------------------------
// Preview player

/// Gives every audio stream its own audio renderer and plays them all, so
/// tracks are switched by volume and stay in sync. Returns the renderers
/// in file order.
fn attach_renderers(item: &IMFPMediaItem, streams: &[u32]) -> Result<Vec<IMFMediaSink>> {
    let mut renderers = Vec::new();
    for &stream in streams {
        let renderer = unsafe { MFCreateAudioRenderer(None) }.context("MFCreateAudioRenderer")?;
        let sink = unsafe { renderer.GetStreamSinkByIndex(0) }.context("no stream sink")?;
        unsafe { item.SetStreamSink(stream, &sink) }.context("SetStreamSink")?;
        unsafe { item.SetStreamSelection(stream, true) }.context("SetStreamSelection")?;
        renderers.push(renderer);
    }
    Ok(renderers)
}

/// Selects the audio streams of `audio` (indices in file order) for playback.
fn select_audio(item: &IMFPMediaItem, streams: &[u32], audio: &[usize]) {
    for (i, &stream) in streams.iter().enumerate() {
        let _ = unsafe { item.SetStreamSelection(stream, audio.contains(&i)) };
    }
}

/// MFPlay without a callback: its state is polled.
struct Player {
    player: IMFPMediaPlayer,
    /// One audio renderer per audio stream (file order), so each track can
    /// be heard or silenced while playing. Empty when they could not be
    /// made: then only the wanted streams are selected.
    renderers: Vec<IMFMediaSink>,
    /// Per audio track (file order): heard or silenced.
    audible: Vec<bool>,
    /// The renderers' volumes still have to be set (they can only be once
    /// the renderers are running).
    volumes_pending: bool,
    /// The media item is set and the first frame shown.
    ready: bool,
    /// A seek to do once the item is ready.
    deferred_seek: Option<i64>,
    seen_playing: bool,
    /// Started muted to reach the paused state (see `poll`).
    priming: bool,
    /// Play was asked before the item was ready.
    play_when_ready: bool,
    muted: bool,
}

impl Player {
    /// `audio`: indices of the audio tracks to hear (in file order).
    fn new(video: HWND, path: &Path, audio: &[usize]) -> Result<Self> {
        let mut player: Option<IMFPMediaPlayer> = None;
        unsafe {
            MFPCreateMediaPlayer(
                PCWSTR::null(),
                false,
                MFP_OPTION_NONE,
                None,
                Some(video),
                Some(&mut player),
            )
        }
        .context("cannot create the preview player")?;
        let player = player.context("no preview player")?;
        let _ = unsafe { player.SetBorderColor(COLORREF(PREVIEW_BG)) };
        let url = HSTRING::from(path.as_os_str());
        let mut item = None;
        unsafe { player.CreateMediaItemFromURL(&url, true, 0, Some(&mut item)) }
            .context("the preview cannot open the clip")?;
        let item = item.context("no media item")?;

        let streams = unsafe { item.GetNumberOfStreams() }.unwrap_or(0);
        let mut audio_streams = Vec::new();
        let mut video_stream = None;
        for stream in 0..streams {
            let Ok(mut value) = (unsafe { item.GetStreamAttribute(stream, &MF_MT_MAJOR_TYPE) })
            else {
                continue;
            };
            let major = unsafe { PropVariantToGUID(&value) }.unwrap_or(GUID::zeroed());
            let _ = unsafe { PropVariantClear(&mut value) };
            if major == MFMediaType_Audio {
                audio_streams.push(stream);
            } else if major == MFMediaType_Video {
                video_stream = Some(stream);
            }
        }
        // Media Foundation's MP4 source lists the tracks in reverse file
        // order. Clip files store the video track first, so finding it after
        // the audio streams tells that the audio order is reversed too.
        if video_stream.is_some_and(|v| audio_streams.iter().all(|&a| a < v)) {
            audio_streams.reverse();
        }
        // Tests stay silent.
        let muted = std::env::var_os(BACKGROUND_ENV).is_some();
        let renderers = attach_renderers(&item, &audio_streams).unwrap_or_else(|e| {
            log_warn!("editor preview: one renderer per track failed: {e:#}");
            Vec::new()
        });
        if renderers.is_empty() {
            select_audio(&item, &audio_streams, audio);
        }
        let audible = (0..audio_streams.len())
            .map(|i| audio.contains(&i))
            .collect();
        unsafe { player.SetMediaItem(&item) }.context("the preview cannot play the clip")?;
        Ok(Self {
            player,
            renderers,
            audible,
            volumes_pending: true,
            ready: false,
            deferred_seek: None,
            seen_playing: false,
            priming: false,
            play_when_ready: false,
            muted,
        })
    }

    /// Finishes the asynchronous setup: pause on the first frame.
    fn poll(&mut self) {
        if self.volumes_pending && self.ready {
            self.volumes_pending = !self.apply_volumes();
        }
        if self.ready {
            return;
        }
        if unsafe { self.player.GetMediaItem() }.is_err() {
            return;
        }
        // Paused shows a frame; stopped shows nothing. The first Pause can
        // be lost while the item is still being set, so ask until it holds.
        // MFPlay cannot pause from stopped: start muted, pause as soon as
        // it plays, then go back to the wanted frame.
        let state = unsafe { self.player.GetState() }.unwrap_or(MFP_MEDIAPLAYER_STATE_STOPPED);
        if state == MFP_MEDIAPLAYER_STATE_STOPPED {
            if !self.priming {
                self.priming = true;
                let _ = unsafe { self.player.SetMute(true) };
                let _ = unsafe { self.player.Play() };
            }
            return;
        }
        if state == MFP_MEDIAPLAYER_STATE_PLAYING {
            let _ = unsafe { self.player.Pause() };
            return;
        }
        if state != MFP_MEDIAPLAYER_STATE_PAUSED {
            return;
        }
        self.ready = true;
        let _ = unsafe { self.player.SetMute(self.muted) };
        self.volumes_pending = !self.apply_volumes();
        let t = self.deferred_seek.take().unwrap_or(0);
        self.seek(t);
        if std::mem::take(&mut self.play_when_ready) {
            self.play();
        }
    }

    /// Hears the audio tracks of `audio` (indices in file order) and silences
    /// the others, without interrupting playback. Returns false when that
    /// needs a new player.
    fn set_audio(&mut self, audio: &[usize]) -> bool {
        if self.renderers.is_empty() {
            return false;
        }
        for (i, audible) in self.audible.iter_mut().enumerate() {
            *audible = audio.contains(&i);
        }
        self.volumes_pending = !self.ready || !self.apply_volumes();
        true
    }

    /// Sets each renderer's volume; false if a renderer is not ready yet.
    fn apply_volumes(&self) -> bool {
        let mut done = true;
        for (renderer, &audible) in self.renderers.iter().zip(&self.audible) {
            let level = if audible { 1.0 } else { 0.0 };
            let set = renderer
                .cast::<IMFGetService>()
                .and_then(|s| unsafe {
                    s.GetService::<IMFAudioStreamVolume>(&MR_STREAM_VOLUME_SERVICE)
                })
                .and_then(|volume| {
                    let channels = unsafe { volume.GetChannelCount() }?;
                    unsafe { volume.SetAllVolumes(&vec![level; channels as usize]) }
                });
            done &= set.is_ok();
        }
        done
    }

    fn seek(&mut self, t: i64) {
        if !self.ready {
            self.deferred_seek = Some(t);
            return;
        }
        let value = propvariant_i64(t);
        let _ = unsafe { self.player.SetPosition(&GUID::zeroed(), &value) };
    }

    fn position(&self) -> Option<i64> {
        let mut value = unsafe { self.player.GetPosition(&GUID::zeroed()) }.ok()?;
        let t = unsafe { PropVariantToInt64(&value) }.ok();
        let _ = unsafe { PropVariantClear(&mut value) };
        t
    }

    fn play(&mut self) {
        if self.ready {
            self.seen_playing = false;
            let _ = unsafe { self.player.Play() };
        } else {
            self.play_when_ready = true;
        }
    }

    fn pause(&mut self) {
        self.play_when_ready = false;
        let _ = unsafe { self.player.Pause() };
    }

    /// Playback ended: the player stopped after it had been playing (right
    /// after Play it still reports the old state for a moment).
    fn is_stopped(&mut self) -> bool {
        let Ok(state) = (unsafe { self.player.GetState() }) else {
            return false;
        };
        if state == MFP_MEDIAPLAYER_STATE_PLAYING {
            self.seen_playing = true;
        }
        self.ready && self.seen_playing && state == MFP_MEDIAPLAYER_STATE_STOPPED
    }

    fn update(&self) {
        let _ = unsafe { self.player.UpdateVideo() };
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = unsafe { self.player.Shutdown() };
    }
}

fn propvariant_i64(value: i64) -> PROPVARIANT {
    let mut pv = PROPVARIANT::default();
    unsafe {
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_I8;
        inner.Anonymous.hVal = value;
    }
    pv
}

// ---------------------------------------------------------------------------
// Window procedures

fn point(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xffff) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i32;
    (x, y)
}

fn run_after(hwnd: HWND, after: Option<After>) {
    match after {
        Some(After::OpenDialog(folder)) => match pick_clip(hwnd, folder.as_deref()) {
            Ok(Some(path)) => {
                if let Some(Err(e)) = with_state(|e| e.load(&path)) {
                    util::error_box(Some(hwnd), &format!("Cannot open the clip:\n{e:#}"));
                }
            }
            Ok(None) => {}
            Err(e) => util::error_box(Some(hwnd), &format!("{e:#}")),
        },
        Some(After::ItemMenu(path, x, y)) => entry_menu(hwnd, &path, x, y),
        Some(After::Delete(path)) => delete_entry(hwnd, &path),
        Some(After::Close) => {
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        Some(After::Nothing) | None => {}
    }
}

unsafe extern "system" fn editor_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut client = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut client) };
            let (w, h) = (client.right.max(1), client.bottom.max(1));
            unsafe {
                let memory = CreateCompatibleDC(Some(hdc));
                let bitmap = CreateCompatibleBitmap(hdc, w, h);
                let old = SelectObject(memory, bitmap.into());
                if with_state(|e| e.paint(memory)).is_none() {
                    fill(memory, client, BACKGROUND);
                }
                let _ = BitBlt(hdc, 0, 0, w, h, Some(memory), 0, 0, SRCCOPY);
                SelectObject(memory, old);
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(memory);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            with_state(|e| {
                // The rename box would no longer sit on its entry.
                e.finish_rename(true);
                e.scroll = e.scroll.clamp(0, e.max_scroll());
                e.layout_video();
                e.invalidate();
            });
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
            info.ptMinTrackSize = POINT {
                x: scale(MIN_W, dpi),
                y: scale(MIN_H, dpi),
            };
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let suggested = unsafe { &*(lparam.0 as *const RECT) };
            with_state(|e| {
                e.dpi = (wparam.0 & 0xffff) as u32;
                e.fonts.delete();
                e.fonts = Fonts::new(e.dpi);
            });
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_ID => {
            with_state(|e| e.on_timer());
            LRESULT(0)
        }
        WM_APP_EVENT => {
            if with_state(|e| e.on_events()).is_none() {
                post_event(hwnd.0 as isize);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = point(lparam);
            with_state(|e| e.on_mouse_down(x, y));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = point(lparam);
            with_state(|e| e.on_mouse_move(x, y));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = point(lparam);
            let after = with_state(|e| e.on_mouse_up(x, y));
            run_after(hwnd, after);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (x, y) = point(lparam);
            let path = with_state(|e| {
                let i = e.item_at(x, y)?;
                Some(e.entries[i].path.clone())
            })
            .flatten();
            if let Some(path) = path {
                let mut p = POINT { x, y };
                let _ = unsafe { ClientToScreen(hwnd, &mut p) };
                run_after(hwnd, Some(After::ItemMenu(path, p.x, p.y)));
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = i32::from((wparam.0 >> 16) as u16 as i16);
            let mut p = POINT {
                x: (lparam.0 & 0xffff) as u16 as i16 as i32,
                y: ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i32,
            };
            let _ = unsafe { ScreenToClient(hwnd, &mut p) };
            with_state(|e| {
                if p.x < e.d(SIDEBAR_W) {
                    e.scroll_by(-delta * e.d(ITEM_H) / 120);
                }
            });
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let brush = with_state(|e| e.edit_brush).flatten();
            match brush {
                Some(brush) => {
                    let hdc = HDC(wparam.0 as _);
                    unsafe {
                        SetTextColor(hdc, COLORREF(tone(TEXT)));
                        SetBkColor(hdc, COLORREF(tone(ROW)));
                    }
                    LRESULT(brush.0 as isize)
                }
                None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        }
        WM_APP_RENAME => {
            if with_state(|e| e.finish_rename(wparam.0 == 1)).is_none() {
                let _ = unsafe { PostMessageW(Some(hwnd), msg, wparam, lparam) };
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_state(|e| {
                e.tracking = false;
                if e.hot.take().is_some() {
                    e.invalidate();
                }
            });
            LRESULT(0)
        }
        WM_SETCURSOR if (lparam.0 & 0xffff) as u32 == HTCLIENT => {
            let mut p = POINT::default();
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p);
                let _ = ScreenToClient(hwnd, &mut p);
            }
            let cursor = with_state(|e| e.cursor(p.x, p.y)).unwrap_or(IDC_ARROW);
            unsafe {
                SetCursor(LoadCursorW(None, cursor).ok());
            }
            LRESULT(1)
        }
        WM_KEYDOWN => {
            let after = with_state(|e| e.on_key(wparam.0 as u16));
            run_after(hwnd, after);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_ID) };
            let state = STATE.with(|cell| cell.borrow_mut().take());
            if let Some(mut editor) = state {
                editor.release_gdi();
                editor.fonts.delete();
                drop(editor);
            }
            OPEN_HWND.with(|cell| cell.set(0));
            if STANDALONE.with(Cell::get) {
                unsafe { PostQuitMessage(0) };
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn video_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let drawn = with_state(|e| match &e.player {
                Some(player) if player.ready => {
                    player.update();
                    true
                }
                _ => false,
            });
            if drawn != Some(true) {
                let mut r = RECT::default();
                let _ = unsafe { GetClientRect(hwnd, &mut r) };
                fill(hdc, r, PREVIEW_BG);
            }
            let _ = unsafe { EndPaint(hwnd, &ps) };
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            with_state(|e| {
                unsafe {
                    let _ = SetFocus(Some(e.hwnd));
                }
                e.toggle_play();
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_times() {
        assert_eq!(format_time(0), "0:00.000");
        assert_eq!(format_time(TICKS_PER_SECOND * 75 + 1_234_567), "1:15.123");
        assert_eq!(format_time(TICKS_PER_SECOND * 3725), "1:02:05.000");
        assert_eq!(format_short(65.0), "1:05");
    }

    #[test]
    fn preview_plays_the_mix_or_every_checked_track() {
        let tracks = |list: &[(&str, bool)]| -> Vec<Track> {
            list.iter()
                .map(|&(name, enabled)| Track {
                    name: name.into(),
                    enabled,
                    peaks: Vec::new(),
                })
                .collect()
        };
        let all = [("Mix", true), ("System audio", true), ("Mic", true)];
        assert_eq!(preview_tracks(&tracks(&all)), [0]);
        let no_mix = [("Mix", false), ("System audio", true), ("Mic", true)];
        assert_eq!(preview_tracks(&tracks(&no_mix)), [1, 2]);
        let none = [("Mix", false), ("System audio", false)];
        assert!(preview_tracks(&tracks(&none)).is_empty());
        assert_eq!(preview_tracks(&tracks(&[("Game", true)])), [0]);
    }
}
