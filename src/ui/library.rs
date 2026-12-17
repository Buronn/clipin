//! The clips folder as the editor's gallery: what is in it, thumbnails and
//! durations from the Windows shell, and the file actions (rename, move to
//! the Recycle Bin).

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HWND, PROPERTYKEY, SIZE};
use windows::Win32::Graphics::Gdi::{DeleteObject, HBITMAP};
use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, IShellItem2,
    IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEOPSTRUCTW, SHFileOperationW,
    SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
};
use windows::core::{GUID, HSTRING, PCWSTR};

/// System.Media.Duration, in 100 ns units.
const PKEY_MEDIA_DURATION: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x64440490_4c8b_11d1_8b70_080036b11a03),
    pid: 3,
};

/// Extensions listed in the gallery: clips and what the editor exports.
const EXTENSIONS: [&str; 4] = ["mp4", "m4a", "mp3", "wav"];

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    /// Lowercase extension.
    pub extension: String,
    pub size: u64,
    pub modified: SystemTime,
}

impl Entry {
    /// MP4 and M4A open in the editor; MP3 and WAV open in the default player.
    pub fn editable(&self) -> bool {
        matches!(self.extension.as_str(), "mp4" | "m4a")
    }

    pub fn has_video(&self) -> bool {
        self.extension == "mp4"
    }
}

/// The clips and exports in `dir`, newest first.
pub fn scan(dir: &Path) -> Vec<Entry> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<Entry> = read
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            let extension = path.extension()?.to_string_lossy().to_ascii_lowercase();
            if !EXTENSIONS.contains(&extension.as_str()) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some(Entry {
                name: path.file_name()?.to_string_lossy().into_owned(),
                extension,
                size: meta.len(),
                modified: meta.modified().ok()?,
                path,
            })
        })
        .collect();
    entries.sort_by(|a, b| b.modified.cmp(&a.modified).then(a.name.cmp(&b.name)));
    entries
}

/// What the shell knows about a file.
pub struct Details {
    pub thumbnail: Option<HBITMAP>,
    pub duration: Option<i64>,
}

/// Thumbnail (videos only, fitted in `size` pixels) and duration of `path`.
/// Needs COM on the calling thread.
pub fn details(path: &Path, video: bool, size: (i32, i32)) -> Details {
    let name = HSTRING::from(shell_path(path).as_os_str());
    let thumbnail = if video {
        unsafe { SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(&name, None) }
            .and_then(|factory| unsafe {
                factory.GetImage(
                    SIZE {
                        cx: size.0,
                        cy: size.1,
                    },
                    SIIGBF_RESIZETOFIT | SIIGBF_THUMBNAILONLY,
                )
            })
            .ok()
    } else {
        None
    };
    let duration = unsafe { SHCreateItemFromParsingName::<_, _, IShellItem2>(&name, None) }
        .and_then(|item| unsafe { item.GetUInt64(&PKEY_MEDIA_DURATION) })
        .ok()
        .map(|d| d as i64);
    Details {
        thumbnail,
        duration,
    }
}

/// The shell refuses paths written with forward slashes.
fn shell_path(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().replace('/', "\\"))
}

pub fn delete_bitmap(bitmap: HBITMAP) {
    let _ = unsafe { DeleteObject(bitmap.into()) };
}

/// Moves `path` to the Recycle Bin, without asking.
pub fn recycle(owner: HWND, path: &Path) -> Result<()> {
    // A list of paths, each null-terminated, ending with an empty one.
    let from: Vec<u16> = shell_path(path)
        .as_os_str()
        .encode_wide()
        .chain([0, 0])
        .collect();
    let mut op = SHFILEOPSTRUCTW {
        hwnd: owner,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 {
        bail!("Windows refused it (error {code:#x}); is the file open in another program?");
    }
    if op.fAnyOperationsAborted.as_bool() {
        bail!("cancelled");
    }
    if path.exists() {
        bail!("the file is still there");
    }
    Ok(())
}

/// Renames `path` to `stem` plus its own extension; returns the new path.
pub fn rename(path: &Path, stem: &str) -> Result<PathBuf> {
    let stem = valid_stem(stem)?;
    let mut name = stem.to_string();
    if let Some(ext) = path.extension() {
        name.push('.');
        name.push_str(&ext.to_string_lossy());
    }
    let target = path.with_file_name(&name);
    if target == path {
        return Ok(target);
    }
    // Only a change of case: the file system sees the same name.
    let same_file =
        target.to_string_lossy().to_lowercase() == path.to_string_lossy().to_lowercase();
    if !same_file && target.exists() {
        bail!("there is already a file named {name}");
    }
    std::fs::rename(path, &target).with_context(|| format!("cannot rename to {name}"))?;
    Ok(target)
}

/// The file name without extension, trimmed, if Windows accepts it.
fn valid_stem(stem: &str) -> Result<&str> {
    let stem = stem.trim();
    if stem.is_empty() {
        bail!("the name is empty");
    }
    if let Some(c) = stem
        .chars()
        .find(|c| c.is_control() || r#"<>:"/\|?*"#.contains(*c))
    {
        bail!("a file name cannot contain {c:?}");
    }
    if stem.ends_with('.') {
        bail!("a file name cannot end with a dot");
    }
    let base = stem.split('.').next().unwrap_or(stem).to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((base.starts_with("COM") || base.starts_with("LPT"))
            && base.len() == 4
            && base.as_bytes()[3].is_ascii_digit());
    if reserved {
        bail!("{stem} is a name reserved by Windows");
    }
    if OsStr::new(stem).encode_wide().count() > 200 {
        bail!("the name is too long");
    }
    Ok(stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stems_are_checked() {
        assert_eq!(valid_stem("  Best play  ").unwrap(), "Best play");
        assert_eq!(valid_stem("v1.2 final").unwrap(), "v1.2 final");
        for bad in [
            "", "   ", "a/b", "what?", "x:y", "dots.", "CON", "com1", "Nul.txt",
        ] {
            assert!(valid_stem(bad).is_err(), "{bad:?} should be refused");
        }
        assert!(valid_stem("console").is_ok());
        assert!(valid_stem("COM10").is_ok());
    }

    #[test]
    fn scans_and_renames() {
        let dir = std::env::temp_dir().join(format!("clipin-library-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a.mp4", "b.MP3", "c.txt", "d.wav.part"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::create_dir(dir.join("e.mp4")).unwrap();
        let names: Vec<String> = scan(&dir).into_iter().map(|e| e.name).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(sorted, ["a.mp4", "b.MP3"]);

        let renamed = rename(&dir.join("a.mp4"), "Best play").unwrap();
        assert_eq!(renamed, dir.join("Best play.mp4"));
        assert!(renamed.exists());
        assert!(rename(&renamed, "b").is_ok(), "b.mp4 does not exist yet");
        assert!(rename(&dir.join("b.mp4"), "b").is_ok(), "same name");
        assert!(rename(&dir.join("b.mp4"), "B").is_ok(), "case only");
        std::fs::write(dir.join("taken.mp4"), b"x").unwrap();
        assert!(rename(&dir.join("B.mp4"), "taken").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
