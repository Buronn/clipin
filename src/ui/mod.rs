//! Tray application: hidden message window, tray menu, global hotkey,
//! notifications and the settings window.
//!
//! All UI state lives on the UI thread in a thread-local `RefCell`. Window
//! procedures can be re-entered (for example while a popup menu runs its
//! own message loop), so handlers never call into Win32 modal functions
//! while the state is borrowed.

mod art;
pub mod editor;
mod icon;
mod library;
mod settings;
mod sound;
mod theme;
mod tray;
mod util;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    ICC_BAR_CLASSES, ICC_HOTKEY_CLASS, ICC_LISTVIEW_CLASSES, ICC_STANDARD_CLASSES,
    ICC_UPDOWN_CLASS, INITCOMMONCONTROLSEX, InitCommonControlsEx,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Shell::{NIN_BALLOONUSERCLICK, NIN_SELECT};

/// NIN_SELECT | NINF_KEY: the icon was activated with the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | 0x1;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, KillTimer, MF_DISABLED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SetForegroundWindow, SetMenuDefaultItem, SetTimer, TPM_BOTTOMALIGN,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WM_APP,
    WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_NULL, WM_SETTINGCHANGE, WM_TIMER,
    WNDCLASSEXW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::config::Config;
use crate::engine::{self, Engine, SavedClip};
use crate::hotkey::Hotkey;
use crate::update::{self, Release};
use crate::{autostart, log_error, log_info, log_warn};
use icon::IconState;
use tray::Tray;

const CLASS_NAME: PCWSTR = w!("ClipinMessageWindow");

pub const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_CLIP_SAVED: u32 = WM_APP + 2;
/// Sent by the settings window: wparam 1 = saved, 0 = cancelled.
pub const WM_APP_SETTINGS_DONE: u32 = WM_APP + 3;
/// Sent by a second instance to bring up the settings window.
const WM_APP_SHOW_SETTINGS: u32 = WM_APP + 4;
/// A background update check or install finished.
const WM_APP_UPDATE: u32 = WM_APP + 5;
/// Sent by the settings window to check for updates now.
pub const WM_APP_CHECK_UPDATE: u32 = WM_APP + 6;
/// Sent by the settings window to download and install the update.
pub const WM_APP_INSTALL_UPDATE: u32 = WM_APP + 8;
/// Sent by the settings window: apply its result and keep it open.
pub const WM_APP_SETTINGS_APPLY: u32 = WM_APP + 7;

const HOTKEY_ID: i32 = 1;
const STATUS_TIMER: usize = 1;
const STATUS_INTERVAL_MS: u32 = 2000;
const UPDATE_TIMER: usize = 2;
const UPDATE_TIMER_MS: u32 = 60 * 60 * 1000;
/// Automatic checks run at most this often.
const UPDATE_CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

const CMD_SAVE: u32 = 1;
const CMD_OPEN_FOLDER: u32 = 2;
const CMD_SETTINGS: u32 = 3;
const CMD_EXIT: u32 = 4;
const CMD_CHECK_UPDATE: u32 = 5;
const CMD_INSTALL_UPDATE: u32 = 6;
const CMD_EDIT: u32 = 7;

enum UpdateEvent {
    Checked {
        manual: bool,
        result: Result<Option<Release>, String>,
    },
    Installed(Result<(), String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BalloonAction {
    EditClip,
}

struct App {
    hwnd: HWND,
    config: Config,
    config_path: PathBuf,
    engine: Option<Engine>,
    tray: Tray,
    registered_hotkey: Option<Hotkey>,
    saving: bool,
    last_clip: Option<PathBuf>,
    saved_tx: Sender<Result<SavedClip, String>>,
    saved_rx: Receiver<Result<SavedClip, String>>,
    reported_error: Option<String>,
    taskbar_created: u32,
    update_busy: bool,
    available_update: Option<Release>,
    update_tx: Sender<UpdateEvent>,
    update_rx: Receiver<UpdateEvent>,
    balloon: BalloonAction,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` with the app state. Returns None if the state is already
/// borrowed further up the stack (re-entrant message).
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(f),
        Err(_) => None,
    })
}

/// The status of the running recording, for the settings window. None when
/// the app state is busy (try again later); Some(None) when not recording.
pub fn live_status() -> Option<Option<std::sync::Arc<engine::Status>>> {
    with_app(|app| {
        app.engine
            .as_ref()
            .map(|e| std::sync::Arc::clone(&e.status))
    })
}

pub fn config_error_box(text: &str) {
    util::warning_box(None, text);
}

/// If another instance is running, asks it to show its settings window.
pub fn signal_existing_instance() -> bool {
    match unsafe { FindWindowW(CLASS_NAME, PCWSTR::null()) } {
        Ok(hwnd) if !hwnd.is_invalid() => {
            let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_SHOW_SETTINGS, WPARAM(0), LPARAM(0)) };
            true
        }
        _ => false,
    }
}

pub fn run(config: Config, config_path: PathBuf) -> Result<()> {
    let controls = INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_STANDARD_CLASSES
            | ICC_LISTVIEW_CLASSES
            | ICC_BAR_CLASSES
            | ICC_HOTKEY_CLASS
            | ICC_UPDOWN_CLASS,
    };
    let _ = unsafe { InitCommonControlsEx(&controls) };

    let instance = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW failed")?;
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(main_proc),
        hInstance: instance.into(),
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&class) } == 0 {
        anyhow::bail!("RegisterClassExW failed");
    }
    // A hidden top-level window (not message-only) so that it receives the
    // TaskbarCreated broadcast when Explorer restarts.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            w!("Clipin"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .context("cannot create the message window")?;

    settings::register_class(instance.into())?;
    editor::register_class(instance.into())?;

    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    theme::set_app_mode(theme::is_dark(&config.theme));
    let tray = Tray::new(hwnd, WM_APP_TRAY);
    if !tray.add() {
        log_warn!("could not add the tray icon (Explorer not running?)");
    }

    let (saved_tx, saved_rx) = channel();
    let (update_tx, update_rx) = channel();
    let mut app = App {
        hwnd,
        config: config.clone(),
        config_path,
        engine: None,
        tray,
        registered_hotkey: None,
        saving: false,
        last_clip: None,
        saved_tx,
        saved_rx,
        reported_error: None,
        taskbar_created,
        update_busy: false,
        available_update: None,
        update_tx,
        update_rx,
        balloon: BalloonAction::EditClip,
    };
    app.start_engine();
    app.register_hotkey(true);
    if let Err(e) = autostart::apply(config.start_with_windows) {
        log_warn!("start with Windows: {e:#}");
    }
    app.refresh_tray();
    APP.with(|cell| *cell.borrow_mut() = Some(app));

    unsafe { SetTimer(Some(hwnd), STATUS_TIMER, STATUS_INTERVAL_MS, None) };
    unsafe { SetTimer(Some(hwnd), UPDATE_TIMER, UPDATE_TIMER_MS, None) };
    with_app(|app| app.auto_check_update());
    if update::take_show_settings() {
        // Started by an update made from the settings: show the result.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_SHOW_SETTINGS, WPARAM(0), LPARAM(0)) };
    }

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if settings::is_dialog_message(&msg) {
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Shutdown: stop recording and remove the tray icon.
    let app = APP.with(|cell| cell.borrow_mut().take());
    if let Some(mut app) = app {
        unsafe {
            let _ = KillTimer(Some(hwnd), STATUS_TIMER);
            let _ = KillTimer(Some(hwnd), UPDATE_TIMER);
        }
        app.unregister_hotkey();
        if let Some(engine) = app.engine.take() {
            engine.stop();
        }
    }
    log_info!("Clipin exited");
    Ok(())
}

impl App {
    fn start_engine(&mut self) {
        match Engine::start(self.config.engine_settings()) {
            Ok(engine) => self.engine = Some(engine),
            Err(e) => {
                log_error!("cannot start recording: {e:#}");
                self.tray
                    .notify("Clipin cannot record", &format!("{e:#}"), true);
            }
        }
    }

    fn register_hotkey(&mut self, notify_failure: bool) {
        self.unregister_hotkey();
        let hotkey = self.config.hotkey();
        let modifiers = HOT_KEY_MODIFIERS(hotkey.modifiers) | MOD_NOREPEAT;
        match unsafe { RegisterHotKey(Some(self.hwnd), HOTKEY_ID, modifiers, hotkey.vk) } {
            Ok(()) => {
                self.registered_hotkey = Some(hotkey);
                log_info!("hotkey {hotkey} registered");
            }
            Err(e) => {
                log_warn!("cannot register hotkey {hotkey}: {}", e.message());
                if notify_failure {
                    self.tray.notify(
                        "Hotkey unavailable",
                        &format!(
                            "{hotkey} is used by another program. Choose another one in Settings."
                        ),
                        true,
                    );
                }
            }
        }
    }

    fn unregister_hotkey(&mut self) {
        if self.registered_hotkey.take().is_some() {
            let _ = unsafe { UnregisterHotKey(Some(self.hwnd), HOTKEY_ID) };
        }
    }

    fn save_clip(&mut self) {
        if self.saving {
            return;
        }
        let Some(engine) = &self.engine else {
            self.chime(sound::Chime::Failed);
            self.tray
                .notify("Nothing to save", "Recording is not running.", true);
            return;
        };
        self.saving = true;
        let buffer = std::sync::Arc::clone(&engine.buffer);
        let secs = self.config.buffer_seconds;
        let dir = self.config.output_dir.clone();
        let tx = self.saved_tx.clone();
        let hwnd = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("save-clip".into())
            .spawn(move || {
                let result = engine::save_clip(&buffer, secs, &dir).map_err(|e| format!("{e:#}"));
                let _ = tx.send(result);
                let _ = unsafe {
                    PostMessageW(
                        Some(HWND(hwnd as _)),
                        WM_APP_CLIP_SAVED,
                        WPARAM(0),
                        LPARAM(0),
                    )
                };
            });
        if let Err(e) = spawned {
            self.saving = false;
            log_error!("cannot start the save thread: {e}");
        }
    }

    fn chime(&self, chime: sound::Chime) {
        if self.config.save_sound {
            sound::play(chime);
        }
    }

    fn on_clip_saved(&mut self) {
        while let Ok(result) = self.saved_rx.try_recv() {
            self.saving = false;
            match result {
                Ok(clip) => {
                    let name = clip
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.chime(sound::Chime::Saved);
                    self.balloon = BalloonAction::EditClip;
                    self.tray.notify(
                        "Clip saved",
                        &format!(
                            "{name}\n{:.0} s, {:.1} MB. Click to edit it.",
                            clip.duration_secs,
                            clip.bytes as f64 / 1e6
                        ),
                        false,
                    );
                    self.last_clip = Some(clip.path);
                }
                Err(e) => {
                    log_error!("saving the clip failed: {e}");
                    self.chime(sound::Chime::Failed);
                    self.tray.notify("Could not save the clip", &e, true);
                }
            }
        }
    }

    fn refresh_tray(&mut self) {
        let hotkey = self.config.hotkey();
        let (state, line) = match &self.engine {
            None => (IconState::Error, "Not recording".to_string()),
            Some(engine) => match engine.status.error() {
                Some(error) => {
                    if self.reported_error.as_deref() != Some(error.as_str()) {
                        self.tray.notify("Recording problem", &error, true);
                        self.reported_error = Some(error.clone());
                    }
                    (
                        IconState::Error,
                        "Recording problem, see the log".to_string(),
                    )
                }
                None => {
                    self.reported_error = None;
                    let info = engine.status.video_info();
                    let short = info.split(',').next().unwrap_or("").trim().to_string();
                    (IconState::Recording, format!("Recording {short}"))
                }
            },
        };
        let tooltip = format!(
            "Clipin - last {} s\n{line}\n{hotkey} saves a clip",
            self.config.buffer_seconds
        );
        self.tray.update(&tooltip, state);
    }

    fn status_line(&self) -> String {
        match &self.engine {
            None => "Not recording".into(),
            Some(engine) => match engine.status.error() {
                Some(e) => {
                    let mut short: String = e.chars().take(60).collect();
                    if e.chars().count() > 60 {
                        short.push_str("...");
                    }
                    format!("Problem: {short}")
                }
                None => format!("Recording: {}", engine.status.video_info()),
            },
        }
    }

    /// Applies a configuration saved from the settings window.
    fn apply_config(&mut self, new: Config) {
        if let Err(e) = new.save(&self.config_path) {
            log_error!("{e:#}");
            util::error_box(None, &format!("The settings could not be saved:\n{e:#}"));
            return;
        }
        let old = std::mem::replace(&mut self.config, new);

        let old_settings = old.engine_settings();
        let new_settings = self.config.engine_settings();
        let needs_restart = old_settings.video != new_settings.video
            || old_settings.audio != new_settings.audio
            || self.engine.is_none();
        if needs_restart {
            log_info!("settings changed, restarting the recording");
            if let Some(engine) = self.engine.take() {
                engine.stop();
            }
            self.start_engine();
        } else if let Some(engine) = self.engine.as_mut() {
            engine.apply_live(self.config.buffer_seconds);
        }

        if old.start_with_windows != self.config.start_with_windows
            && let Err(e) = autostart::apply(self.config.start_with_windows)
        {
            log_warn!("start with Windows: {e:#}");
            util::warning_box(
                None,
                &format!("Could not change \"Start with Windows\":\n{e:#}"),
            );
        }
        self.register_hotkey(true);
        self.refresh_tray();
    }

    /// Checks for updates if enabled and the last check is a day old.
    fn auto_check_update(&mut self) {
        if !self.config.check_updates || self.available_update.is_some() {
            return;
        }
        let stamp = update::stamp_path();
        let recent = std::fs::metadata(&stamp)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < UPDATE_CHECK_EVERY);
        if !recent {
            self.check_update(false);
        }
    }

    fn check_update(&mut self, manual: bool) {
        if self.update_busy {
            return;
        }
        if manual {
            update::set_phase(update::Phase::Checking);
        }
        self.update_busy = true;
        let tx = self.update_tx.clone();
        let hwnd = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                let result = update::check().map_err(|e| format!("{e:#}"));
                if result.is_ok()
                    && let Some(dir) = update::stamp_path().parent()
                {
                    let _ = std::fs::create_dir_all(dir);
                    let _ = std::fs::write(update::stamp_path(), update::CURRENT_VERSION);
                }
                let _ = tx.send(UpdateEvent::Checked { manual, result });
                post(hwnd, WM_APP_UPDATE);
            });
        if let Err(e) = spawned {
            self.update_busy = false;
            log_error!("cannot start the update check: {e}");
        }
    }

    fn install_update(&mut self) {
        let Some(release) = self.available_update.clone() else {
            return;
        };
        if self.update_busy {
            return;
        }
        self.update_busy = true;
        update::set_phase(update::Phase::Downloading {
            version: release.version.clone(),
            received: 0,
            total: None,
        });
        let tx = self.update_tx.clone();
        let hwnd = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("update-install".into())
            .spawn(move || {
                let version = release.version.clone();
                let result = update::install(&release, |received, total| {
                    update::set_phase(update::Phase::Downloading {
                        version: version.clone(),
                        received,
                        total,
                    });
                })
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(UpdateEvent::Installed(result));
                post(hwnd, WM_APP_UPDATE);
            });
        if let Err(e) = spawned {
            self.update_busy = false;
            log_error!("cannot start the update: {e}");
        }
    }

    /// Returns true when the application must exit (update installed).
    fn on_update_event(&mut self) -> bool {
        let mut exit = false;
        while let Ok(event) = self.update_rx.try_recv() {
            self.update_busy = false;
            match event {
                UpdateEvent::Checked { manual, result } => match result {
                    Ok(Some(release)) => {
                        log_info!("update available: {}", release.version);
                        update::set_phase(update::Phase::Available(release.version.clone()));
                        self.available_update = Some(release);
                    }
                    Ok(None) => {
                        if manual {
                            update::set_phase(update::Phase::UpToDate);
                        }
                    }
                    Err(e) => {
                        log_warn!("update check failed: {e}");
                        if manual {
                            update::set_phase(update::Phase::Failed {
                                message: e,
                                retry: false,
                            });
                        }
                    }
                },
                UpdateEvent::Installed(Ok(())) => {
                    let version = self.available_update.as_ref().map(|r| r.version.clone());
                    update::set_phase(update::Phase::Restarting(version.unwrap_or_default()));
                    exit = true;
                }
                UpdateEvent::Installed(Err(e)) => {
                    log_error!("update failed: {e}");
                    update::set_phase(update::Phase::Failed {
                        message: e,
                        retry: true,
                    });
                }
            }
        }
        exit
    }

    fn settings_input(&self) -> settings::Input {
        settings::Input {
            config: self.config.clone(),
            owner: self.hwnd,
        }
    }
}

fn post(hwnd: isize, msg: u32) {
    let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), msg, WPARAM(0), LPARAM(0)) };
}

/// Actions that must run without the app state borrowed.
enum Deferred {
    None,
    Menu,
    Settings,
}

fn open_settings() {
    let Some(input) = with_app(|app| {
        app.unregister_hotkey();
        app.settings_input()
    }) else {
        return;
    };
    if let Err(e) = settings::open(input) {
        log_error!("cannot open settings: {e:#}");
        util::error_box(None, &format!("Cannot open the settings window:\n{e:#}"));
        with_app(|app| app.register_hotkey(false));
    }
}

/// Opens the editor with the gallery of the clips folder and a clip loaded:
/// `path`, or else the last saved clip, or else the newest clip there.
fn open_editor(path: Option<PathBuf>) {
    let Some((last, dir, theme_setting)) = with_app(|app| {
        (
            app.last_clip.clone(),
            app.config.output_dir.clone(),
            app.config.theme.clone(),
        )
    }) else {
        return;
    };
    // The last clip may have been renamed or deleted from the gallery since.
    let path = path
        .or(last.filter(|p| p.exists()))
        .or_else(|| editor::newest_clip(&dir));
    if let Err(e) = editor::open(path.as_deref(), &dir, theme::is_dark(&theme_setting)) {
        log_error!("cannot open the editor: {e:#}");
        util::error_box(None, &format!("Cannot open the clip in the editor:\n{e:#}"));
    }
}

fn show_menu(hwnd: HWND) {
    let Some((hotkey, status, recording, update, update_busy)) = with_app(|app| {
        (
            app.config.hotkey(),
            app.status_line(),
            app.engine.is_some(),
            app.available_update.as_ref().map(|r| r.version.clone()),
            app.update_busy,
        )
    }) else {
        return;
    };

    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let save_label = HSTRING::from(format!("Save clip\t{hotkey}"));
    let status_label = HSTRING::from(status);
    unsafe {
        let save_flags = if recording {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let _ = AppendMenuW(menu, save_flags, CMD_SAVE as usize, &save_label);
        let _ = AppendMenuW(menu, MF_STRING, CMD_EDIT as usize, w!("Clips..."));
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_OPEN_FOLDER as usize,
            w!("Open clips folder"),
        );
        let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS as usize, w!("Settings..."));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, &status_label);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let busy = if update_busy { MF_GRAYED } else { MF_STRING };
        match &update {
            Some(version) => {
                let label = HSTRING::from(format!("Install Clipin {version}"));
                let _ = AppendMenuW(menu, busy, CMD_INSTALL_UPDATE as usize, &label);
            }
            None => {
                let _ = AppendMenuW(
                    menu,
                    busy,
                    CMD_CHECK_UPDATE as usize,
                    w!("Check for updates"),
                );
            }
        }
        let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT as usize, w!("Exit"));
        let _ = SetMenuDefaultItem(menu, CMD_SAVE, 0);
    }

    let mut point = POINT::default();
    let _ = unsafe { GetCursorPos(&mut point) };
    // Required so the menu closes when clicking elsewhere.
    let _ = unsafe { SetForegroundWindow(hwnd) };
    let command = unsafe {
        TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            point.x,
            point.y,
            None,
            hwnd,
            None,
        )
    }
    .0 as u32;
    let _ = unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) };
    let _ = unsafe { DestroyMenu(menu) };

    match command {
        CMD_SAVE => {
            with_app(|app| app.save_clip());
        }
        CMD_OPEN_FOLDER => {
            if let Some(dir) = with_app(|app| app.config.output_dir.clone()) {
                util::open_folder(&dir);
            }
        }
        CMD_SETTINGS => open_settings(),
        CMD_EDIT => open_editor(None),
        CMD_CHECK_UPDATE => {
            with_app(|app| app.check_update(true));
        }
        CMD_INSTALL_UPDATE => {
            // The settings window shows the download.
            with_app(|app| app.install_update());
            open_settings();
        }
        CMD_EXIT => {
            settings::close();
            editor::close();
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        _ => {}
    }
}

unsafe extern "system" fn main_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let repost = || {
        let _ = unsafe { PostMessageW(Some(hwnd), msg, wparam, lparam) };
    };
    let mut deferred = Deferred::None;

    match msg {
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_ID => {
            if with_app(|app| app.save_clip()).is_none() {
                repost();
            }
            return LRESULT(0);
        }
        WM_APP_TRAY => {
            // NOTIFYICON_VERSION_4: the event is in the low word of lparam.
            let event = (lparam.0 & 0xffff) as u32;
            match event {
                WM_CONTEXTMENU => deferred = Deferred::Menu,
                NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONDBLCLK => deferred = Deferred::Settings,
                NIN_BALLOONUSERCLICK => {
                    let action = with_app(|app| (app.balloon, app.last_clip.clone()));
                    if let Some((BalloonAction::EditClip, Some(path))) = action {
                        open_editor(Some(path));
                    }
                }
                _ => {}
            }
        }
        WM_APP_CLIP_SAVED => {
            if with_app(|app| app.on_clip_saved()).is_none() {
                repost();
            }
            return LRESULT(0);
        }
        WM_APP_SETTINGS_DONE => {
            let saved = wparam.0 == 1;
            let pending = if saved { settings::take_result() } else { None };
            let handled = with_app(|app| {
                match pending {
                    Some(config) => app.apply_config(config),
                    None => app.register_hotkey(false),
                }
                // Undo a theme previewed in the settings and not saved.
                theme::set_app_mode(theme::is_dark(&app.config.theme));
            });
            if handled.is_none() {
                log_warn!("settings result arrived while busy; ignored");
            }
            return LRESULT(0);
        }
        WM_APP_SETTINGS_APPLY => {
            let handled = with_app(|app| {
                if let Some(config) = settings::take_result() {
                    app.apply_config(config);
                }
                // The settings window stays open: keep the hotkey free so
                // its hotkey field can capture it.
                app.unregister_hotkey();
            });
            if handled.is_none() {
                repost();
            }
            return LRESULT(0);
        }
        WM_APP_SHOW_SETTINGS => deferred = Deferred::Settings,
        WM_APP_UPDATE => {
            match with_app(|app| app.on_update_event()) {
                Some(true) => {
                    settings::close();
                    editor::close();
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                Some(false) => {}
                None => repost(),
            }
            return LRESULT(0);
        }
        WM_APP_CHECK_UPDATE => {
            with_app(|app| app.check_update(true));
            return LRESULT(0);
        }
        WM_APP_INSTALL_UPDATE => {
            if with_app(|app| app.install_update()).is_none() {
                repost();
            }
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == UPDATE_TIMER => {
            with_app(|app| app.auto_check_update());
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == STATUS_TIMER => {
            with_app(|app| app.refresh_tray());
            return LRESULT(0);
        }
        WM_SETTINGCHANGE => {
            // Tray menu: follow the Windows app mode when the theme is "system".
            with_app(|app| theme::set_app_mode(theme::is_dark(&app.config.theme)));
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {
            let is_taskbar_created = with_app(|app| app.taskbar_created == msg).unwrap_or(false);
            if is_taskbar_created && msg != 0 {
                with_app(|app| {
                    app.tray.add();
                    app.refresh_tray();
                });
                return LRESULT(0);
            }
        }
    }

    match deferred {
        Deferred::Menu => show_menu(hwnd),
        Deferred::Settings => open_settings(),
        Deferred::None => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
