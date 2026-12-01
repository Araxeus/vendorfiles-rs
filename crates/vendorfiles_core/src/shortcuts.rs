//! Shortcuts: menu entries that start a dependency's programs.
//!
//! - Windows gets a `.lnk` in a `vendor` folder of the current user's Start menu, which holds
//!   only vendor's shortcuts.
//! - Linux gets a `.desktop` entry in `~/.local/share/applications`.
//! - macOS has no per-user menu for a bare program, so nothing is made there.
//!
//! The lockfile lists every shortcut written by its file name in the menu folder, so an update
//! or an uninstall removes exactly those, and a lock from another machine names the same files.
//! A lockfile can come from anywhere, so a shortcut is only removed when it is provably vendor's:
//! a `.desktop` entry carries its owner's marker, and a `.lnk` is listed in this machine's
//! [ownership record](crate::ownership).

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{Result, VendorError};
use crate::fsx::expand_home;
use crate::ownership::{Owner, ownership_key};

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
/// [`VendorError::InvalidShortcutKey`] for a value of another shape, a name no system can take,
/// two names that differ only in case, or a path that is absolute or climbs out of the folder.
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
        usable_name(&shortcut.name)
            && !target.is_empty()
            && !target.starts_with('/')
            && !target.contains(':')
            && !target.chars().any(char::is_control)
            && !target.split('/').any(|part| part == "..")
    };
    // Windows compares names without case, so `App` and `app` would be one file.
    let mut folded: Vec<String> = shortcuts.iter().map(|s| s.name.to_lowercase()).collect();
    folded.sort();
    folded.dedup();
    if shortcuts.iter().all(plain) && folded.len() == shortcuts.len() {
        Ok(shortcuts)
    } else {
        Err(invalid())
    }
}

/// Whether `name` can name a shortcut file on every system: no folder separators, wildcards or
/// control characters, no Windows device name, and no trailing dot or space.
fn usable_name(name: &str) -> bool {
    const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
    let lower = name.to_lowercase();
    let numbered = (lower.starts_with("com") || lower.starts_with("lpt"))
        && lower.len() == 4
        && lower.ends_with(|c: char| c.is_ascii_digit());
    !name.trim().is_empty()
        && !DEVICES.contains(&lower.as_str())
        && !numbered
        && !name.ends_with(['.', ' '])
        && !name.chars().any(char::is_control)
        && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
}

/// A file's name without its folders or extension, which a shortcut shows by default.
fn stem(target: &str) -> String {
    Path::new(target).file_stem().map_or_else(
        || target.to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    )
}

/// The folder vendor writes the current user's menu entries to, if this system has one.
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
                .join("Programs")
                .join("vendor"),
        );
    }
    if cfg!(target_os = "macos") {
        return None;
    }
    Some(crate::fsx::xdg_folder("XDG_DATA_HOME", "~/.local/share").join("applications"))
}

/// The file name `shortcut` of dependency `owner` takes in the menu folder.
fn file_name(owner: &str, shortcut: &Shortcut) -> String {
    if cfg!(windows) {
        return format!("{}.lnk", shortcut.name);
    }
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
    format!("{id}.desktop")
}

/// The file names `shortcuts` of dependency `owner` take, as the lockfile lists them. None on a
/// system without a menu.
#[must_use]
pub fn names(owner: &str, shortcuts: &[Shortcut]) -> Vec<String> {
    if menu_folder().is_none() {
        return Vec::new();
    }
    shortcuts
        .iter()
        .map(|shortcut| file_name(owner, shortcut))
        .collect()
}

/// Where the shortcut file `name`, as the lockfile lists it, sits in the menu.
#[must_use]
pub fn location(name: &str) -> Option<PathBuf> {
    listed_path(&menu_folder()?, name)
}

/// The targets in lockfile order, for a system where shortcuts are written.
#[must_use]
pub fn targets(shortcuts: &[Shortcut]) -> Vec<String> {
    if menu_folder().is_none() {
        return Vec::new();
    }
    shortcuts
        .iter()
        .map(|shortcut| shortcut.target.clone())
        .collect()
}

fn owner_marker(config: &Path, owner: &str) -> String {
    format!("X-Vendor-Owner={}", ownership_key(config, owner))
}

/// The path of a shortcut the lockfile lists by `name`, or `None` for a name that is not a
/// shortcut file of this system. A lockfile can come from anywhere, so nothing else is touched.
fn listed_path(menu: &Path, name: &str) -> Option<PathBuf> {
    let extension = if cfg!(windows) { ".lnk" } else { ".desktop" };
    let plain = name.ends_with(extension)
        && !name.contains(['/', '\\', ':'])
        && !name.starts_with('.')
        && !name.chars().any(char::is_control);
    plain.then(|| menu.join(name))
}

/// Writes `shortcuts` of dependency `owner`, whose files are in `folder`, and returns their file
/// names.
///
/// The update or uninstall before this one removed vendor's own shortcuts, so a file already at a
/// shortcut's path is someone else's, and is left alone.
///
/// # Errors
///
/// [`VendorError::ShortcutTaken`] when a shortcut's path holds someone else's file, and an I/O
/// error when one can't be written or recorded. Either way the shortcuts written before it are
/// removed, so a failure leaves none behind.
pub fn write(
    owner: &str,
    config: &Path,
    folder: &Path,
    shortcuts: &[Shortcut],
) -> Result<Vec<String>> {
    let Some(menu) = menu_folder().filter(|_| !shortcuts.is_empty()) else {
        return Ok(Vec::new());
    };
    let record = Owner::new(config, owner)?;
    let marker = owner_marker(config, owner);
    write_in(&menu, &record, &marker, owner, folder, shortcuts)
}

fn write_in(
    menu: &Path,
    record: &Owner,
    marker: &str,
    owner: &str,
    folder: &Path,
    shortcuts: &[Shortcut],
) -> Result<Vec<String>> {
    std::fs::create_dir_all(menu).map_err(|source| VendorError::WriteFile {
        path: menu.to_owned(),
        source,
    })?;
    let mut written: Vec<String> = Vec::new();
    for shortcut in shortcuts {
        let name = file_name(owner, shortcut);
        let path = menu.join(&name);
        let made = if path.exists() {
            Err(VendorError::ShortcutTaken {
                name: owner.to_owned(),
                path: path.display().to_string(),
            })
        } else {
            create(
                &path,
                &crate::fsx::anchor(folder, &shortcut.target),
                &shortcut.name,
                marker,
            )
        };
        let made = made.and_then(|()| {
            written.push(name.clone());
            record.update(|record| {
                if !record.shortcuts.contains(&name) {
                    record.shortcuts.push(name);
                }
            })
        });
        if let Err(error) = made {
            for name in &written {
                let _ = std::fs::remove_file(menu.join(name));
            }
            let _ = record.update(|record| record.shortcuts.retain(|name| !written.contains(name)));
            return Err(error);
        }
    }
    Ok(written)
}

/// Removes the shortcuts a lockfile lists by `names`. One already gone is fine, and a name that
/// is not a shortcut file in the menu folder is ignored.
///
/// On Windows the `vendor` folder goes too once it is empty, so the Start menu keeps no empty
/// entry.
pub fn remove(owner: &str, config: &Path, names: &[String]) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let Some(menu) = menu_folder() else {
        return Ok(());
    };
    let record = Some(Owner::new(config, owner)?);
    remove_in(&menu, record.as_ref(), &owner_marker(config, owner), names)?;
    if cfg!(windows) && !names.is_empty() {
        let _ = std::fs::remove_dir(&menu);
    }
    Ok(())
}

fn remove_in(menu: &Path, record: Option<&Owner>, marker: &str, names: &[String]) -> Result<()> {
    let recorded = record
        .map(|record| record.load().shortcuts)
        .unwrap_or_default();
    for name in names {
        let Some(path) = listed_path(menu, name) else {
            continue;
        };
        let ours = if cfg!(windows) {
            recorded.contains(name)
        } else {
            owns_desktop_entry(&path, marker)?
        };
        if ours
            && let Err(source) = std::fs::remove_file(&path)
            && source.kind() != std::io::ErrorKind::NotFound
        {
            return Err(VendorError::DeleteFailed { path, source });
        }
    }
    if let Some(record) = record {
        record.update(|record| record.shortcuts.retain(|name| !names.contains(name)))?;
    }
    Ok(())
}

fn owns_desktop_entry(path: &Path, marker: &str) -> Result<bool> {
    let read_error = |source| VendorError::ReadFile {
        path: path.to_owned(),
        source,
    };
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(read_error(e)),
        Ok(meta) if !meta.is_file() => return Ok(false),
        Ok(_) => {}
    }
    let text = std::fs::read_to_string(path).map_err(read_error)?;
    let mut lines = text.lines();
    Ok(lines.next() == Some("[Desktop Entry]") && lines.next() == Some(marker))
}

#[cfg(windows)]
fn create(path: &Path, target: &Path, _name: &str, _marker: &str) -> Result<()> {
    let failed = |reason: String| VendorError::ShortcutFailed {
        path: path.display().to_string(),
        reason,
    };
    // `mslnk` reads the target as UTF-8 and writes it as a drive path.
    if target.to_str().is_none() || target.to_string_lossy().starts_with(r"\\") {
        return Err(failed("its target is not a plain drive path".to_owned()));
    }
    let mut link = mslnk::ShellLink::new(target).map_err(|error| failed(error.to_string()))?;
    if let Some(parent) = target.parent() {
        link.set_working_dir(Some(parent.display().to_string()));
    }
    link.create_lnk(path)
        .map_err(|error| failed(error.to_string()))
}

#[cfg(not(windows))]
fn create(path: &Path, target: &Path, name: &str, marker: &str) -> Result<()> {
    use std::io::Write as _;

    let entry = desktop_entry(name, target).replacen(
        "[Desktop Entry]\n",
        &format!("[Desktop Entry]\n{marker}\n"),
        1,
    );
    let mut output = std::fs::File::create_new(path)?;
    if let Err(error) = output.write_all(entry.as_bytes()) {
        drop(output);
        let _ = std::fs::remove_file(path);
        return Err(error.into());
    }
    Ok(())
}

/// A desktop entry that starts `target`, shown as `name`.
///
/// Values are strings, where a backslash is written `\\`. `Exec` also quotes its argument, where
/// a quote, backtick, dollar sign or backslash takes a backslash first, and `%` is written `%%`.
#[cfg_attr(windows, allow(dead_code))]
fn desktop_entry(name: &str, target: &Path) -> String {
    let string = |text: &str| text.replace('\\', "\\\\");
    let quoted: String = target
        .display()
        .to_string()
        .chars()
        .flat_map(|c| {
            let escape = matches!(c, '"' | '`' | '$' | '\\');
            escape.then_some('\\').into_iter().chain(Some(c))
        })
        .collect::<String>()
        .replace('%', "%%");
    let mut entry = format!(
        "[Desktop Entry]\nType=Application\nName={}\nExec=\"{}\"\nTerminal=false\n",
        string(name),
        string(&quoted)
    );
    if let Some(folder) = target.parent() {
        entry.push_str("Path=");
        entry.push_str(&string(&folder.display().to_string()));
        entry.push('\n');
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::{Shortcut, desktop_entry, file_name, listed_path, parse};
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
            json!({ "App": "a", "app": "b" }),
            json!(["x/app", "y/app"]),
            json!({ "CON": "a" }),
            json!({ "com1": "a" }),
            json!({ "App.": "a" }),
            json!({ "A\nExec=evil": "a" }),
            json!("a\nb"),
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
        let name = file_name("my tool", &shortcut("App One", "a"));
        if cfg!(windows) {
            assert_eq!(name, "App One.lnk");
        } else {
            assert_eq!(name, "vendor-my_tool-App_One.desktop");
        }
    }

    #[test]
    fn windows_shortcuts_live_in_their_own_folder() {
        let menu = super::menu_folder();
        if cfg!(windows) {
            assert!(menu.unwrap().ends_with("Start Menu/Programs/vendor"));
        }
    }

    #[test]
    fn only_a_shortcut_file_in_the_menu_folder_is_ever_removed() {
        let menu = Path::new("/menu");
        let ours = if cfg!(windows) {
            "App.lnk"
        } else {
            "vendor-a-App.desktop"
        };
        assert_eq!(listed_path(menu, ours), Some(menu.join(ours)));
        for foreign in [
            "../thesis.lnk",
            "C:/Users/x/thesis.docx",
            "/home/x/.bashrc",
            "notes.txt",
            "sub/App.lnk",
            "sub/vendor-a-App.desktop",
        ] {
            assert_eq!(listed_path(menu, foreign), None, "{foreign}");
        }
    }

    #[test]
    fn a_desktop_entry_escapes_what_its_format_reserves() {
        let entry = desktop_entry("Tool", Path::new("/opt/100% \"x\"/tool"));
        assert!(
            entry.contains(r#"Exec="/opt/100%% \\"x\\"/tool""#),
            "{entry}"
        );
    }

    #[test]
    fn desktop_cleanup_recognizes_the_workspace_and_dependency() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vendor-example-tool.desktop");
        let config = directory.path().join("vendor.json");
        let owner = super::owner_marker(&config, "example");
        let other = super::owner_marker(&config, "different");
        std::fs::write(&path, "[Desktop Entry]\nName=Other app\n").unwrap();
        assert!(!super::owns_desktop_entry(&path, &owner).unwrap());
        std::fs::write(&path, format!("[Desktop Entry]\n{owner}\n")).unwrap();
        assert!(!super::owns_desktop_entry(&path, &other).unwrap());
        assert!(super::owns_desktop_entry(&path, &owner).unwrap());
    }

    #[test]
    fn a_shortcut_goes_only_when_this_machine_wrote_it() {
        let directory = tempfile::tempdir().unwrap();
        let menu = directory.path().join("menu");
        let folder = directory.path().join("app");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("app.exe"), "").unwrap();
        let record = crate::ownership::Owner::at(directory.path().join("record.json"));
        let marker = super::owner_marker(&directory.path().join("vendor.json"), "app");
        let names = super::write_in(
            &menu,
            &record,
            &marker,
            "app",
            &folder,
            &[shortcut("App", "app.exe")],
        )
        .unwrap();
        assert_eq!(record.load().shortcuts, names);

        // A cloned project's lockfile names the same file, with no record of writing it.
        let stranger = crate::ownership::Owner::at(directory.path().join("other.json"));
        super::remove_in(&menu, Some(&stranger), "X-Vendor-Owner=0", &names).unwrap();
        assert!(menu.join(&names[0]).exists());

        super::remove_in(&menu, Some(&record), &marker, &names).unwrap();
        assert!(!menu.join(&names[0]).exists());
        assert_eq!(record.load().shortcuts, Vec::<String>::new());
    }
    #[cfg(windows)]
    #[test]
    fn a_shortcut_that_cannot_be_deleted_keeps_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let names = vec!["App.lnk".to_owned()];
        let record = crate::ownership::Owner::at(dir.path().join("record.json"));
        record
            .update(|state| state.shortcuts.clone_from(&names))
            .unwrap();
        std::fs::create_dir(dir.path().join(&names[0])).unwrap();
        assert!(super::remove_in(dir.path(), Some(&record), "", &names).is_err());
        assert_eq!(record.load().shortcuts, names);
    }
}
