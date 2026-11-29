//! Shortcuts: menu entries that start a dependency's programs.
//!
//! - Windows gets a `.lnk` in the current user's Start menu.
//! - Linux gets a `.desktop` entry in `~/.local/share/applications`.
//! - macOS has no per-user menu for a bare program, so nothing is made there.
//!
//! The lockfile lists every shortcut written, so an update or an uninstall removes exactly those.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{Result, VendorError};
use crate::fsx::expand_home;

/// One shortcut: the name a menu shows, and the file it starts, relative to the dependency folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub name: String,
    pub target: String,
}

/// The `shortcut` key: `true` for one per `bin` command, a path or a list of them, or a map of
/// names to paths.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Key {
    Flag(bool),
    One(String),
    Many(Vec<String>),
    Named(indexmap::IndexMap<String, String>),
}

/// The shortcuts `value` asks for, given the dependency's `bin` commands.
///
/// # Errors
///
/// [`VendorError::InvalidShortcutKey`] for a value of another shape, or a path that is absolute
/// or climbs out of the folder.
pub fn parse(name: &str, value: &serde_json::Value, bin: &[String]) -> Result<Vec<Shortcut>> {
    let invalid = || VendorError::InvalidShortcutKey {
        name: name.to_owned(),
    };
    let key: Key = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    let named = |target: &String| Shortcut {
        name: stem(target),
        target: target.clone(),
    };
    let shortcuts: Vec<Shortcut> = match key {
        Key::Flag(false) => Vec::new(),
        Key::Flag(true) => bin.iter().map(named).collect(),
        Key::One(target) => vec![named(&target)],
        Key::Many(targets) => targets.iter().map(named).collect(),
        Key::Named(map) => map
            .into_iter()
            .map(|(name, target)| Shortcut { name, target })
            .collect(),
    };
    let plain = |shortcut: &Shortcut| {
        let target = shortcut.target.replace('\\', "/");
        !shortcut.name.trim().is_empty()
            && !shortcut
                .name
                .contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !target.is_empty()
            && !target.starts_with('/')
            && !target.contains(':')
            && !target.split('/').any(|part| part == "..")
    };
    if shortcuts.iter().all(plain) {
        Ok(shortcuts)
    } else {
        Err(invalid())
    }
}

/// A file's name without its folders or extension, which a shortcut shows by default.
fn stem(target: &str) -> String {
    Path::new(target).file_stem().map_or_else(
        || target.to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    )
}

/// The folder this system keeps the current user's menu entries in, if it has one.
#[must_use]
pub fn menu_folder() -> Option<PathBuf> {
    if cfg!(windows) {
        let roaming = std::env::var_os("APPDATA").map_or_else(
            || PathBuf::from(expand_home("~/AppData/Roaming")),
            PathBuf::from,
        );
        return Some(
            roaming
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }
    if cfg!(target_os = "macos") {
        return None;
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|data| !data.is_empty())
        .map_or_else(
            || PathBuf::from(expand_home("~/.local/share")),
            PathBuf::from,
        );
    Some(data.join("applications"))
}

/// Where `shortcut` of dependency `owner` is written, in `menu`.
fn path_of(menu: &Path, owner: &str, shortcut: &Shortcut) -> PathBuf {
    if cfg!(windows) {
        menu.join(format!("{}.lnk", shortcut.name))
    } else {
        // Desktop entry ids share one folder, so the dependency's name keeps them apart.
        let id: String = format!("vendor-{owner}-{}", shortcut.name)
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        menu.join(format!("{id}.desktop"))
    }
}

/// Where `shortcuts` of dependency `owner` are written, as the lockfile lists them.
#[must_use]
pub fn paths(owner: &str, shortcuts: &[Shortcut]) -> Vec<String> {
    menu_folder().map_or_else(Vec::new, |menu| {
        shortcuts
            .iter()
            .map(|shortcut| path_of(&menu, owner, shortcut).display().to_string())
            .collect()
    })
}

/// Writes `shortcuts` of dependency `owner`, whose files are in `folder`, and returns the paths
/// written.
///
/// The update or uninstall before this one removed vendor's own shortcuts, so a file already at a
/// shortcut's path is someone else's, and is left alone.
///
/// # Errors
///
/// [`VendorError::ShortcutTaken`] when a shortcut's path holds someone else's file, and an I/O
/// error when one can't be written.
pub fn write(owner: &str, folder: &Path, shortcuts: &[Shortcut]) -> Result<Vec<String>> {
    let Some(menu) = menu_folder().filter(|_| !shortcuts.is_empty()) else {
        return Ok(Vec::new());
    };
    std::fs::create_dir_all(&menu)?;
    let mut written = Vec::new();
    for shortcut in shortcuts {
        let path = path_of(&menu, owner, shortcut);
        let display = path.display().to_string();
        if path.exists() {
            return Err(VendorError::ShortcutTaken {
                name: owner.to_owned(),
                path: display,
            });
        }
        let target = crate::fsx::anchor(folder, &shortcut.target);
        create(&path, &target, &shortcut.name)?;
        written.push(display);
    }
    Ok(written)
}

/// Removes the shortcuts at `paths`, which a lockfile recorded. One already gone is fine.
pub fn remove(paths: &[String]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(windows)]
fn create(path: &Path, target: &Path, _name: &str) -> Result<()> {
    let failed = |reason: String| VendorError::ShortcutFailed {
        path: path.display().to_string(),
        reason,
    };
    let mut link = mslnk::ShellLink::new(target).map_err(|error| failed(error.to_string()))?;
    if let Some(parent) = target.parent() {
        link.set_working_dir(Some(parent.display().to_string()));
    }
    link.create_lnk(path)
        .map_err(|error| failed(error.to_string()))
}

#[cfg(not(windows))]
fn create(path: &Path, target: &Path, name: &str) -> Result<()> {
    // The Exec key quotes its argument, and a quote, backslash, backtick or dollar sign inside
    // takes a backslash.
    let quoted: String = target
        .display()
        .to_string()
        .chars()
        .flat_map(|c| {
            let escape = matches!(c, '"' | '`' | '$' | '\\');
            escape.then_some('\\').into_iter().chain(Some(c))
        })
        .collect();
    let folder = target.parent().map(|parent| parent.display().to_string());
    let mut entry = format!(
        "[Desktop Entry]\nType=Application\nName={name}\nExec=\"{quoted}\"\nTerminal=false\n"
    );
    if let Some(folder) = folder {
        entry.push_str(&format!("Path={folder}\n"));
    }
    std::fs::write(path, entry)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Shortcut, parse, path_of};
    use serde_json::json;
    use std::path::Path;

    fn shortcut(name: &str, target: &str) -> Shortcut {
        Shortcut {
            name: name.to_owned(),
            target: target.to_owned(),
        }
    }

    #[test]
    fn every_form_of_the_key_parses() {
        let bin = ["libexec/app/app.exe".to_owned()];
        assert_eq!(
            parse("app", &json!(true), &bin).unwrap(),
            [shortcut("app", "libexec/app/app.exe")]
        );
        assert_eq!(parse("app", &json!(false), &bin).unwrap(), []);
        assert_eq!(
            parse("app", &json!("App.exe"), &[]).unwrap(),
            [shortcut("App", "App.exe")]
        );
        assert_eq!(
            parse("app", &json!(["a/One.exe", "Two.exe"]), &[]).unwrap(),
            [shortcut("One", "a/One.exe"), shortcut("Two", "Two.exe")]
        );
        assert_eq!(
            parse("app", &json!({ "My App": "app.exe" }), &[]).unwrap(),
            [shortcut("My App", "app.exe")]
        );
    }

    #[test]
    fn a_path_outside_the_folder_or_a_bad_name_is_refused() {
        for bad in [
            json!("../x.exe"),
            json!("/usr/bin/x"),
            json!("C:/x.exe"),
            json!({ "a/b": "x.exe" }),
            json!(7),
        ] {
            let error = parse("app", &bad, &[]).unwrap_err().to_string();
            assert!(
                error.contains("vendorDependencies.app.shortcut"),
                "{bad}: {error}"
            );
        }
    }

    #[test]
    fn a_desktop_entry_id_names_its_dependency() {
        let path = path_of(Path::new("/menu"), "my tool", &shortcut("App One", "a"));
        if cfg!(windows) {
            assert!(path.ends_with("App One.lnk"));
        } else {
            assert!(path.ends_with("vendor-my_tool-App_One.desktop"));
        }
    }
}
