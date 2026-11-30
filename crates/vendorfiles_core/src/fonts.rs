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
    crate::fsx::xdg_folder("XDG_DATA_HOME", "~/.local/share").join("fonts")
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

/// Makes the fonts among `files`, which dependency `owner` of the config at `config` wrote into
/// `folder`, usable.
///
/// On Windows each one is listed in this machine's [ownership record](crate::ownership), so it is
/// unregistered later whatever the config or lockfile say by then.
///
/// # Errors
///
/// On Windows, an error when a font can't be listed in the registry, loaded or recorded.
#[cfg_attr(
    not(windows),
    expect(clippy::unnecessary_wraps, reason = "only Windows can fail")
)]
pub fn register(owner: &str, config: &Path, folder: &Path, files: &[PathBuf]) -> Result<()> {
    let fonts: Vec<PathBuf> = files
        .iter()
        .filter(|file| is_font(file))
        .map(|font| std::path::absolute(font).unwrap_or_else(|_| font.clone()))
        .collect();
    if fonts.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        let record = crate::ownership::Owner::new(config, owner)?;
        for font in &fonts {
            windows::register(owner, font)?;
            record.update(|record| {
                if !record.fonts.contains(font) {
                    record.fonts.push(font.clone());
                }
            })?;
        }
        windows::announce();
        let _ = folder;
    }
    #[cfg(not(windows))]
    {
        let _ = (owner, config, fonts);
        refresh(folder);
    }
    Ok(())
}

/// Stops using the fonts dependency `owner` registered, before they are replaced or deleted.
///
/// The fonts come from this machine's ownership record, or from the fonts among `files` for an
/// install from before vendor kept one. Windows keeps a loaded font's file open, so it is
/// unloaded first. Nothing here fails, since a font that was never registered has nothing to undo.
#[cfg_attr(
    not(windows),
    expect(clippy::missing_const_for_fn, reason = "only Windows unloads fonts")
)]
pub fn unregister(owner: &str, config: &Path, files: &[PathBuf]) {
    #[cfg(windows)]
    {
        let record = crate::ownership::Owner::new(config, owner).ok();
        let recorded = record
            .as_ref()
            .map(|record| record.load().fonts)
            .unwrap_or_default();
        let fonts: Vec<&PathBuf> = if recorded.is_empty() {
            files.iter().filter(|file| is_font(file)).collect()
        } else {
            recorded.iter().collect()
        };
        if fonts.is_empty() {
            return;
        }
        for font in fonts {
            windows::unregister(owner, font);
        }
        windows::announce();
        if let Some(record) = record {
            let _ = record.update(|record| record.fonts.clear());
        }
    }
    #[cfg(not(windows))]
    let _ = (owner, config, files);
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

/// The name the registry lists `font` under: the dependency that owns it, its file stem, a hash of
/// its path and its kind. The owner keeps two dependencies' `Regular.ttf` apart.
///
/// The path is hashed the way Windows compares paths, so two spellings of one file list alike.
#[cfg_attr(not(windows), allow(dead_code))]
fn listed_name(owner: &str, font: &Path) -> String {
    use sha2::{Digest, Sha256};

    let path = crate::hex(&Sha256::digest(path_key(font)));
    let stem = font
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let opentype = font
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("otf") || ext.eq_ignore_ascii_case("otc"));
    format!(
        "{owner}: {stem} [{path}] ({})",
        if opentype { "OpenType" } else { "TrueType" }
    )
}

/// `font` as Windows compares it: absolute and normalised, with `\` separators, case-folded.
#[cfg_attr(not(windows), allow(dead_code))]
fn path_key(font: &Path) -> String {
    let path = std::path::absolute(font).unwrap_or_else(|_| font.to_path_buf());
    crate::fsx::normalize(&path)
        .to_string_lossy()
        .replace('/', "\\")
        .to_lowercase()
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
    pub(super) fn register(owner: &str, font: &Path) -> Result<()> {
        let failed = |reason: String| VendorError::FontRegistration {
            font: font.display().to_string(),
            reason,
        };
        let name = super::listed_name(owner, font);
        let key = windows_registry::CURRENT_USER
            .create(FONTS_KEY)
            .map_err(|error| failed(error.to_string()))?;
        key.set_string(&name, font.to_string_lossy().as_ref())
            .map_err(|error| failed(error.to_string()))?;
        // SAFETY: a NUL-terminated wide path that outlives the call.
        let loaded = unsafe { AddFontResourceW(wide(font).as_ptr()) };
        if loaded == 0 {
            let _ = key.remove_value(&name);
            return Err(failed("Windows could not load it".to_owned()));
        }
        Ok(())
    }

    /// Unloads `font` and removes its listings, ignoring either one that isn't there.
    ///
    /// A listing goes only when it belongs to `owner` and points at `font`, however the path is
    /// spelled.
    pub(super) fn unregister(owner: &str, font: &Path) {
        // SAFETY: a NUL-terminated wide path that outlives the call.
        unsafe {
            RemoveFontResourceW(wide(font).as_ptr());
        }
        let Ok(key) = windows_registry::CURRENT_USER.open(FONTS_KEY) else {
            return;
        };
        let Ok(values) = key.values() else {
            return;
        };
        let prefix = format!("{owner}: ");
        let wanted = super::path_key(font);
        let listed: Vec<String> = values
            .filter(|(name, data)| {
                name.starts_with(&prefix)
                    && String::try_from(data.clone())
                        .is_ok_and(|path| super::path_key(Path::new(&path)) == wanted)
            })
            .map(|(name, _)| name)
            .collect();
        for name in listed {
            let _ = key.remove_value(&name);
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
        assert!(listed_name("fonts", Path::new("C:/f/A/Regular.ttf")).ends_with(" (TrueType)"));
        assert!(listed_name("fonts", Path::new("C:/f/A/Regular.otf")).ends_with(" (OpenType)"));
        assert_ne!(
            listed_name("fonts", Path::new("C:/f/A/Regular.ttf")),
            listed_name("fonts", Path::new("C:/f/B/Regular.ttf"))
        );
    }

    #[test]
    fn two_spellings_of_one_font_list_alike() {
        if cfg!(windows) {
            assert_eq!(
                listed_name("fonts", Path::new("C:/f/A/../A/Regular.ttf")),
                listed_name("fonts", Path::new(r"c:\F\a\Regular.ttf"))
            );
        }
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
