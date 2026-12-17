//! Clip editor: preview a clip, pick the part to keep, choose which audio
//! tracks go along, and export it as MP4, M4A, MP3 or WAV.
//!
//! The window is painted by hand with the palette of the settings window.
//! The preview is Media Foundation's simple player (MFPlay) in a child
//! window, polled on a timer. Waveforms and exports run on worker threads
//! and report back with a posted message.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DeleteDC, DeleteObject,
    EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, HBRUSH, HDC, HFONT, InvalidateRect,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, SelectObject, SetBkMode, TRANSPARENT,
};
use windows::Win32::Media::MediaFoundation::{
    IMFPMediaPlayer, MF_MT_MAJOR_TYPE, MFMediaType_Audio, MFP_MEDIAPLAYER_STATE_PAUSED,
    MFP_MEDIAPLAYER_STATE_PLAYING, MFP_MEDIAPLAYER_STATE_STOPPED, MFP_OPTION_NONE,
    MFPCreateMediaPlayer,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PropVariantClear, PropVariantToGUID, PropVariantToInt64,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Variant::VT_I8;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_CONTROL, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT,
    VK_SPACE, VK_UP,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetMessageW, GetSystemMetrics, HTCLIENT, HWND_BOTTOM, IDC_ARROW, IDC_HAND, IDC_SIZEWE,
    IsWindow, KillTimer, LoadCursorW, LoadIconW, MINMAXINFO, MSG, MoveWindow, PostMessageW,
    PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetCursor, SetForegroundWindow, SetTimer,
    SetWindowPos, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CHILD,
    WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::{GUID, HSTRING, PCWSTR, w};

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
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 30;
/// Waveform resolution over the whole clip.
const WAVE_BUCKETS: usize = 1600;
/// Minimum time between two seeks while dragging.
const SEEK_INTERVAL_MS: u128 = 40;
/// Set to start the editor without taking the focus (for tests).
const BACKGROUND_ENV: &str = "CLIPIN_EDITOR_BACKGROUND";

// Layout in 96-DPI pixels.
const CLIENT_W: i32 = 1120;
const CLIENT_H: i32 = 780;
const MIN_W: i32 = 760;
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

const GLYPH_PLAY: &str = "\u{E768}";
const GLYPH_PAUSE: &str = "\u{E769}";
const GLYPH_PREVIOUS: &str = "\u{E892}";
const GLYPH_NEXT: &str = "\u{E893}";
const GLYPH_FOLDER: &str = "\u{E838}";
const GLYPH_OPEN: &str = "\u{E8E5}";
const GLYPH_CHECK: &str = "\u{E73E}";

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

/// Opens `path` in the editor, reusing the window when it is already open.
pub fn open(path: &Path, dark: bool) -> Result<()> {
    let activate = std::env::var_os(BACKGROUND_ENV).is_none();
    let raw = OPEN_HWND.with(Cell::get);
    if raw != 0 && unsafe { IsWindow(Some(HWND(raw as _))) }.as_bool() {
        let hwnd = HWND(raw as _);
        let loaded = with_state(|e| e.load(path));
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

    let media = Arc::new(demux::read(path)?);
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
        last_seek: Instant::now(),
        events_tx,
        events_rx,
        tracking: false,
        load_id: 0,
    };
    settings::set_dark(dark);
    theme::allow_dark(hwnd, dark);
    theme::title_bar(hwnd, dark);
    editor.set_clip(path, media);
    STATE.with(|cell| *cell.borrow_mut() = Some(editor));
    OPEN_HWND.with(|cell| cell.set(hwnd.0 as isize));
    with_state(|e| e.layout_video());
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
    let path = match path {
        Some(path) => path,
        None => newest_clip(&config.output_dir)
            .with_context(|| format!("no clips in {}", config.output_dir.display()))?,
    };
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
    register_class(instance)?;
    let dark = theme::is_dark(&config.theme);
    theme::set_app_mode(dark);
    STANDALONE.with(|s| s.set(true));
    open(&path, dark)?;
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
    Waves { id: u64, peaks: Vec<Vec<f32>> },
    Exported(Result<(Vec<PathBuf>, u128), String>),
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
    last_seek: Instant,
    events_tx: Sender<Event>,
    events_rx: Receiver<Event>,
    tracking: bool,
    load_id: u64,
}

/// What a handler wants done once the state is no longer borrowed (modal
/// dialogs run their own message loop and would re-enter the window).
enum After {
    Nothing,
    OpenDialog(Option<PathBuf>),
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
        let audio = clip.tracks.iter().position(|t| t.enabled);
        match Player::new(self.video, &clip.path, audio) {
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

    /// Plays the first checked track in the preview (reloads the player).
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
        let before = clip.tracks.iter().position(|t| t.enabled);
        clip.tracks[index].enabled = !clip.tracks[index].enabled;
        let after = clip.tracks.iter().position(|t| t.enabled);
        if before != after {
            self.reload_player();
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
                self.drag = Some(Drag::Playhead);
                if self.playing {
                    self.toggle_play();
                }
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
                Drag::Playhead => {}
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
            left: margin,
            top: d(8),
            right: open.left - d(12),
            bottom: d(34),
        };
        let info = RECT {
            left: margin,
            top: d(34),
            right: open.left - d(12),
            bottom: d(54),
        };

        // Footer and the card with the timeline.
        let footer = RECT {
            left: 0,
            top: h - d(FOOTER_H),
            right: w,
            bottom: h,
        };
        let card_h = d(TRANSPORT_H + TIMELINE_H + 10) + track_count * d(TRACK_H);
        let card = RECT {
            left: margin,
            top: footer.top - d(12) - card_h,
            right: w - margin,
            bottom: footer.top - d(12),
        };
        let video = RECT {
            left: margin,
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
        let export_label = rect(margin, fy, d(72), d(BUTTON_H));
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

        // Header.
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
        if self.clip.as_ref().is_some_and(|c| c.media.video.is_none()) {
            draw_label(
                hdc,
                layout.video,
                "No video in this file",
                self.fonts.body,
                PREVIEW_TEXT,
            );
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
            while s < seconds {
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

// ---------------------------------------------------------------------------
// Preview player

/// MFPlay without a callback: its state is polled.
struct Player {
    player: IMFPMediaPlayer,
    /// The media item is set and the first frame shown.
    ready: bool,
    /// A seek to do once the item is ready.
    deferred_seek: Option<i64>,
    seen_playing: bool,
    /// Started muted to reach the paused state (see `poll`).
    priming: bool,
    muted: bool,
}

impl Player {
    /// `audio`: index of the audio track to hear (in file order), if any.
    fn new(video: HWND, path: &Path, audio: Option<usize>) -> Result<Self> {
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

        // Hear only one audio track: several would play on top of each other.
        let streams = unsafe { item.GetNumberOfStreams() }.unwrap_or(0);
        let mut audio_index = 0;
        for stream in 0..streams {
            let Ok(mut value) = (unsafe { item.GetStreamAttribute(stream, &MF_MT_MAJOR_TYPE) })
            else {
                continue;
            };
            let major = unsafe { PropVariantToGUID(&value) }.unwrap_or(GUID::zeroed());
            let _ = unsafe { PropVariantClear(&mut value) };
            if major == MFMediaType_Audio {
                let _ = unsafe { item.SetStreamSelection(stream, Some(audio_index) == audio) };
                audio_index += 1;
            }
        }
        // Tests stay silent.
        let muted = std::env::var_os(BACKGROUND_ENV).is_some();
        unsafe { player.SetMediaItem(&item) }.context("the preview cannot play the clip")?;
        Ok(Self {
            player,
            ready: false,
            deferred_seek: None,
            seen_playing: false,
            priming: false,
            muted,
        })
    }

    /// Finishes the asynchronous setup: pause on the first frame.
    fn poll(&mut self) {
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
        let t = self.deferred_seek.take().unwrap_or(0);
        self.seek(t);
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
        }
    }

    fn pause(&mut self) {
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
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut p);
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
            if let Some(editor) = state {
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
}
