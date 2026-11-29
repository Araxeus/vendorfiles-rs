//! Fonts: dependencies whose files are installed for the current user to use as fonts.
//!
//! A font dependency's folder is a subfolder of the user font folder, named after it.
//!
//! - Windows lists each font under `HKCU\...\Fonts` with its full path, and loads it with
//!   `AddFontResourceW`, so running programs see it at once.
//! - Linux reads `~/.local/share/fonts` once `fc-cache` has refreshed it.
//! - macOS reads `~/Library/Fonts` as it is.

use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::fsx::expand_home;

/// The `vendorFolder` stand-in a font dependency resolves through: the user font folder.
pub const FONT_FOLDER: &str = "{fontFolder}";

/// The file extensions of fonts the three systems load.
const FONT_EXTENSIONS: [&str; 4] = ["ttf", "otf", "ttc", "otc"];

/// The folder the current user's fonts live in.
#[must_use]
pub fn user_folder() -> PathBuf {
    if cfg!(windows) {
        let local = std::env::var_os("LOCALAPPDATA").map_or_else(
            || PathBuf::from(expand_home("~/AppData/Local")),
            PathBuf::from,
        );
        return local.join("Microsoft").join("Windows").join("Fonts");
    }
    if cfg!(target_os = "macos") {
        return PathBuf::from(expand_home("~/Library/Fonts"));
    }
    std::env::var_os("XDG_DATA_HOME")
        .filter(|data| !data.is_empty())
        .map_or_else(
            || PathBuf::from(expand_home("~/.local/share")),
            PathBuf::from,
        )
        .join("fonts")
}

/// Whether `path` names a font file.
#[must_use]
pub fn is_font(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            FONT_EXTENSIONS
                .iter()
                .any(|font| ext.eq_ignore_ascii_case(font))
        })
}

/// Makes the fonts among `files` usable, after they are written.
///
/// # Errors
///
/// On Windows, an error when a font can't be listed in the registry or loaded.
pub fn register(files: &[PathBuf]) -> Result<()> {
    let fonts: Vec<&PathBuf> = files.iter().filter(|file| is_font(file)).collect();
    #[cfg(windows)]
    {
        for font in &fonts {
            windows::register(font)?;
        }
        if !fonts.is_empty() {
            windows::announce();
        }
    }
    #[cfg(not(windows))]
    if let Some(folder) = fonts.first().and_then(|font| font.parent()) {
        refresh(folder);
    }
    Ok(())
}

/// Stops using the fonts among `files`, before they are replaced or deleted.
///
/// Windows keeps a loaded font's file open, so it is unloaded first. Nothing here fails, since
/// a font that was never registered has nothing to undo.
pub fn unregister(files: &[PathBuf]) {
    #[cfg(windows)]
    {
        let fonts: Vec<&PathBuf> = files.iter().filter(|file| is_font(file)).collect();
        for font in &fonts {
            windows::unregister(font);
        }
        if !fonts.is_empty() {
            windows::announce();
        }
    }
    #[cfg(not(windows))]
    let _ = files;
}

/// Refreshes Linux's font cache for `folder`, after fonts there change.
///
/// Best effort: a system without `fc-cache` finds new fonts at its next scan.
pub fn refresh(folder: &Path) {
    if cfg!(target_os = "linux") {
        let _ = std::process::Command::new("fc-cache")
            .arg("-f")
            .arg(folder)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// The name the registry lists `font` under: its file stem and its kind.
#[cfg_attr(not(windows), allow(dead_code))]
fn listed_name(font: &Path) -> String {
    let stem = font
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let opentype = font
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("otf") || ext.eq_ignore_ascii_case("otc"));
    format!(
        "{stem} ({})",
        if opentype { "OpenType" } else { "TrueType" }
    )
}

#[cfg(windows)]
#[allow(unsafe_code, reason = "GDI and window messages have no safe wrapper")]
mod windows {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Graphics::Gdi::{AddFontResourceW, RemoveFontResourceW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_FONTCHANGE,
    };

    use crate::error::{Result, VendorError};

    /// Where Windows lists the current user's fonts.
    const FONTS_KEY: &str = r"Software\Microsoft\Windows NT\CurrentVersion\Fonts";

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    /// Lists `font` for the current user and loads it.
    pub(super) fn register(font: &Path) -> Result<()> {
        let failed = |reason: String| VendorError::FontRegistration {
            font: font.display().to_string(),
            reason,
        };
        windows_registry::CURRENT_USER
            .create(FONTS_KEY)
            .and_then(|key| {
                key.set_string(super::listed_name(font), font.to_string_lossy().as_ref())
            })
            .map_err(|error| failed(error.to_string()))?;
        // SAFETY: a NUL-terminated wide path that outlives the call.
        let loaded = unsafe { AddFontResourceW(wide(font).as_ptr()) };
        if loaded == 0 {
            return Err(failed("Windows could not load it".to_owned()));
        }
        Ok(())
    }

    /// Unloads `font` and removes its listing, ignoring either one that isn't there.
    pub(super) fn unregister(font: &Path) {
        // SAFETY: a NUL-terminated wide path that outlives the call.
        unsafe {
            RemoveFontResourceW(wide(font).as_ptr());
        }
        if let Ok(key) = windows_registry::CURRENT_USER.create(FONTS_KEY) {
            let _ = key.remove_value(super::listed_name(font));
        }
    }

    /// Tells running programs the fonts changed. A program that doesn't answer within a second
    /// is skipped rather than waited for.
    pub(super) fn announce() {
        // SAFETY: a broadcast with no pointers; the result is not needed.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_FONTCHANGE,
                0,
                0,
                SMTO_ABORTIFHUNG,
                1000,
                std::ptr::null_mut(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_font, listed_name, user_folder};
    use std::path::Path;

    #[test]
    fn only_font_files_count() {
        assert!(is_font(Path::new("JetBrainsMonoNerdFont-Regular.ttf")));
        assert!(is_font(Path::new("a.OTF")));
        assert!(!is_font(Path::new("OFL.txt")));
        assert!(!is_font(Path::new("README")));
    }

    #[test]
    fn the_registry_name_says_the_font_kind() {
        assert_eq!(
            listed_name(Path::new("C:/f/A-Bold.ttf")),
            "A-Bold (TrueType)"
        );
        assert_eq!(listed_name(Path::new("C:/f/B.otf")), "B (OpenType)");
    }

    #[test]
    fn the_user_font_folder_is_per_user() {
        let folder = user_folder();
        assert!(
            folder.ends_with("Fonts") || folder.ends_with("fonts"),
            "{folder:?}"
        );
    }
}
