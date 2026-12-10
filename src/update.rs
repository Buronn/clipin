//! Self-update from the GitHub releases of the project.
//!
//! The release workflow publishes `clipin.exe` and `clipin.exe.sha256`.
//! An update is downloaded next to the logs, verified against the
//! checksum, and swapped in: Windows lets a running executable be renamed,
//! so the current file becomes `clipin.exe.old`, the new one takes its
//! place, and the new process deletes the old file once this one exits.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::core::{HSTRING, PCWSTR, w};

use crate::config;
use crate::{log_info, log_warn};

const LATEST_RELEASE: &str = "https://api.github.com/repos/Buronn/clipin/releases/latest";
const EXE_ASSET: &str = "clipin.exe";
const CHECKSUM_ASSET: &str = "clipin.exe.sha256";
/// Refuse absurd downloads (the executable is about 1 MB).
const MAX_DOWNLOAD: usize = 64 * 1024 * 1024;
/// Command-line flag the new process is started with.
pub const AFTER_UPDATE_FLAG: &str = "--after-update";

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Flag after the process id: open the settings window once running.
pub const SHOW_SETTINGS_FLAG: &str = "--show-settings";

/// Where the update stands, as shown in the settings window.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Phase {
    /// Nothing to show.
    #[default]
    Idle,
    /// A check asked for by the user is running.
    Checking,
    UpToDate,
    Available(String),
    Downloading {
        version: String,
        received: u64,
        /// None when the server does not say the size.
        total: Option<u64>,
    },
    /// Installed; the new version is starting.
    Restarting(String),
    Failed {
        message: String,
        /// Whether there is an update to try again.
        retry: bool,
    },
    /// This process is the version just installed.
    Updated(String),
}

static PHASE: Mutex<Phase> = Mutex::new(Phase::Idle);
static SHOW_SETTINGS: AtomicBool = AtomicBool::new(false);

pub fn phase() -> Phase {
    PHASE.lock().map(|p| p.clone()).unwrap_or_default()
}

pub fn set_phase(phase: Phase) {
    if let Ok(mut current) = PHASE.lock() {
        *current = phase;
    }
}

/// Whether this process was started by an update made from the settings
/// window, which then opens again to show the result. Returns true once.
pub fn take_show_settings() -> bool {
    SHOW_SETTINGS.swap(false, Ordering::Relaxed)
}

#[derive(Clone, Debug)]
pub struct Release {
    /// Version without the leading "v", e.g. "0.2.0".
    pub version: String,
    /// Release page, for the notes.
    pub page: String,
    exe_url: String,
    checksum_url: String,
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// Asks GitHub for the latest release. Returns it only if it is newer than
/// this build and carries the executable and its checksum.
pub fn check() -> Result<Option<Release>> {
    let (status, body) = http_request(LATEST_RELEASE, "application/vnd.github+json", None)?;
    if status == 404 {
        // No release has been published yet.
        return Ok(None);
    }
    check_status(status, LATEST_RELEASE)?;
    let release: GithubRelease =
        serde_json::from_slice(&body).context("unexpected answer from GitHub")?;
    let version = release.tag_name.trim_start_matches('v').to_string();
    if !is_newer(&version, CURRENT_VERSION) {
        return Ok(None);
    }
    let asset = |name: &str| {
        release
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
            .map(|a| a.browser_download_url.clone())
    };
    let (Some(exe_url), Some(checksum_url)) = (asset(EXE_ASSET), asset(CHECKSUM_ASSET)) else {
        log_warn!("release {version} has no {EXE_ASSET} with checksum; ignoring it");
        return Ok(None);
    };
    Ok(Some(Release {
        version,
        page: release.html_url,
        exe_url,
        checksum_url,
    }))
}

/// Downloads and verifies the release, then replaces the running
/// executable and starts the new version. The caller must exit right after.
pub fn install(release: &Release, progress: impl Fn(u64, Option<u64>)) -> Result<()> {
    let checksum_text = http_get(&release.checksum_url, "application/octet-stream")?;
    let expected = parse_checksum(&String::from_utf8_lossy(&checksum_text))
        .context("the release checksum file is malformed")?;
    let (status, exe) = http_request(
        &release.exe_url,
        "application/octet-stream",
        Some(&progress),
    )?;
    check_status(status, &release.exe_url)?;
    let actual = hex(&sha256(&exe)?);
    if actual != expected {
        bail!("the downloaded file is corrupt (checksum mismatch)");
    }

    let current = std::env::current_exe().context("cannot locate the running executable")?;
    let staged = current.with_extension("exe.new");
    let old = old_path(&current);
    std::fs::write(&staged, &exe)
        .with_context(|| format!("cannot write {} (no permission?)", staged.display()))?;
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&current, &old)
        .with_context(|| format!("cannot move {}", current.display()))?;
    if let Err(e) = std::fs::rename(&staged, &current) {
        // Put the running version back so the next start still works.
        let _ = std::fs::rename(&old, &current);
        return Err(e).with_context(|| format!("cannot replace {}", current.display()));
    }

    std::process::Command::new(&current)
        .arg(AFTER_UPDATE_FLAG)
        .arg(std::process::id().to_string())
        .arg(SHOW_SETTINGS_FLAG)
        .spawn()
        .context("cannot start the new version")?;
    log_info!("updated to {}; restarting", release.version);
    Ok(())
}

/// Run by the new version: waits for the previous process to exit and
/// removes its executable.
pub fn finish(previous_pid: Option<u32>, show_settings: bool) {
    set_phase(Phase::Updated(CURRENT_VERSION.to_string()));
    SHOW_SETTINGS.store(show_settings, Ordering::Relaxed);
    if let Some(pid) = previous_pid
        && let Ok(handle) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
    {
        let waited = unsafe { WaitForSingleObject(handle, 15_000) };
        let _ = unsafe { CloseHandle(handle) };
        if waited != WAIT_OBJECT_0 {
            log_warn!("previous Clipin process did not exit in time");
        }
    }
    cleanup();
    log_info!("running version {CURRENT_VERSION}");
}

/// Deletes the executable left behind by an earlier update.
pub fn cleanup() {
    if let Ok(current) = std::env::current_exe() {
        let old = old_path(&current);
        if old.exists() {
            for _ in 0..10 {
                if std::fs::remove_file(&old).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        }
    }
}

fn old_path(current: &Path) -> PathBuf {
    current.with_extension("exe.old")
}

/// Where the last automatic check time is stored.
pub fn stamp_path() -> PathBuf {
    config::local_data_dir().join("last-update-check")
}

/// "1.10.0" > "1.9.3"; missing parts count as zero; any suffix after a
/// dash (pre-release) makes a version older than the plain one.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    fn parse(v: &str) -> (Vec<u64>, bool) {
        let (main, pre) = match v.split_once('-') {
            Some((main, _)) => (main, true),
            None => (v, false),
        };
        let mut parts: Vec<u64> = main
            .split('.')
            .map(|p| p.trim().parse().unwrap_or(0))
            .collect();
        parts.resize(3, 0);
        (parts, pre)
    }
    let (a, a_pre) = parse(candidate);
    let (b, b_pre) = parse(current);
    match a.cmp(&b) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => b_pre && !a_pre,
    }
}

/// Accepts "<hex>" or "<hex>  clipin.exe" (sha256sum format).
fn parse_checksum(text: &str) -> Option<String> {
    let hash = text.split_whitespace().next()?.to_ascii_lowercase();
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hash)
}

fn sha256(data: &[u8]) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) }
        .ok()
        .context("SHA-256 failed")?;
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A WinHTTP handle closed on drop.
struct Handle(*mut core::ffi::c_void);

impl Handle {
    fn new(raw: *mut core::ffi::c_void, what: &str) -> Result<Self> {
        if raw.is_null() {
            Err(windows::core::Error::from_thread()).with_context(|| format!("{what} failed"))
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// HTTPS GET that must succeed.
fn http_get(url: &str, accept: &str) -> Result<Vec<u8>> {
    let (status, body) = http_request(url, accept, None)?;
    check_status(status, url)?;
    Ok(body)
}

fn check_status(status: u32, url: &str) -> Result<()> {
    match status {
        200 => Ok(()),
        404 => bail!("not found ({url})"),
        403 | 429 => bail!("GitHub refused the request (rate limit); try again later"),
        other => bail!("HTTP {other} from {url}"),
    }
}

/// HTTPS GET following redirects (GitHub serves assets from another host).
/// Returns the final status code and the body.
fn http_request(
    url: &str,
    accept: &str,
    progress: Option<&dyn Fn(u64, Option<u64>)>,
) -> Result<(u32, Vec<u8>)> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| anyhow!("only https URLs are allowed: {url}"))?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };

    let session = Handle::new(
        unsafe {
            WinHttpOpen(
                w!("Clipin-Updater"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        },
        "WinHttpOpen",
    )?;
    unsafe { WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000) }
        .context("WinHttpSetTimeouts failed")?;
    let connection = Handle::new(
        unsafe {
            WinHttpConnect(
                session.0,
                &HSTRING::from(host),
                INTERNET_DEFAULT_HTTPS_PORT,
                0,
            )
        },
        "WinHttpConnect",
    )?;
    let request = Handle::new(
        unsafe {
            WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        },
        "WinHttpOpenRequest",
    )?;
    let headers: Vec<u16> = format!("Accept: {accept}\r\n").encode_utf16().collect();
    unsafe { WinHttpAddRequestHeaders(request.0, &headers, 0x2000_0000) } // WINHTTP_ADDREQ_FLAG_ADD
        .context("WinHttpAddRequestHeaders failed")?;
    unsafe { WinHttpSendRequest(request.0, None, None, 0, 0, 0) }
        .with_context(|| format!("cannot reach {host}"))?;
    unsafe { WinHttpReceiveResponse(request.0, std::ptr::null_mut()) }
        .with_context(|| format!("no answer from {host}"))?;

    let mut status = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut _),
            &mut size,
            std::ptr::null_mut(),
        )
    }
    .context("cannot read the HTTP status")?;
    if status != 200 {
        return Ok((status, Vec::new()));
    }

    let mut length = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let total = unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut length as *mut u32 as *mut _),
            &mut size,
            std::ptr::null_mut(),
        )
    }
    .ok()
    .map(|_| u64::from(length))
    .filter(|&n| n > 0);
    if let Some(report) = progress {
        report(0, total);
    }

    let mut body = Vec::new();
    loop {
        let mut available = 0u32;
        unsafe { WinHttpQueryDataAvailable(request.0, &mut available) }
            .context("download interrupted")?;
        if available == 0 {
            break;
        }
        let start = body.len();
        body.resize(start + available as usize, 0);
        let mut read = 0u32;
        unsafe {
            WinHttpReadData(
                request.0,
                body[start..].as_mut_ptr() as *mut _,
                available,
                &mut read,
            )
        }
        .context("download interrupted")?;
        body.truncate(start + read as usize);
        if body.len() > MAX_DOWNLOAD {
            bail!("download too large");
        }
        if let Some(report) = progress {
            report(body.len() as u64, total);
        }
    }
    Ok((status, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_ordering() {
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("1.10.0", "1.9.3"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(is_newer("0.2.0", "0.2.0-beta"));
        assert!(!is_newer("0.2.0-beta", "0.2.0"));
    }

    #[test]
    fn checksum_formats() {
        let hash = "a".repeat(64);
        assert_eq!(parse_checksum(&hash), Some(hash.clone()));
        assert_eq!(
            parse_checksum(&format!("{}  clipin.exe\n", hash.to_uppercase())),
            Some(hash)
        );
        assert_eq!(parse_checksum("xyz"), None);
    }

    #[test]
    fn sha256_known_value() {
        assert_eq!(
            hex(&sha256(b"abc").unwrap()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;
    use std::cell::RefCell;

    /// Downloads the published executable and checks that the progress is
    /// reported along the way. Needs the network: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn download_reports_progress() {
        let url = "https://github.com/Buronn/clipin/releases/latest/download/clipin.exe";
        let reports = RefCell::new(Vec::new());
        let report =
            |received: u64, total: Option<u64>| reports.borrow_mut().push((received, total));
        let (status, body) =
            http_request(url, "application/octet-stream", Some(&report)).expect("download");
        assert_eq!(status, 200);
        let reports = reports.into_inner();
        let (last, total) = *reports.last().expect("some progress");
        assert!(reports.len() > 2, "only {} reports", reports.len());
        assert_eq!(last, body.len() as u64);
        assert_eq!(total, Some(body.len() as u64));
        println!("{} reports for {} bytes", reports.len(), body.len());
    }
}
