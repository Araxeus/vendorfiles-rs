//! The Apps & Features entries installers write, under the registry's `Uninstall` keys.
//!
//! An install is tracked by the entry it created. vendor reads every entry before and after the
//! installer runs, and the difference is what it installed. That holds whatever the installer
//! named its key, and it holds for upgrades too, which rewrite the entry's version.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use windows_registry::{CURRENT_USER, Key, LOCAL_MACHINE};

const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
const UNINSTALL_32: &str = r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall";

/// Every place Apps & Features reads entries from: machine-wide in both registry views, then the
/// current user's.
const ROOTS: [(&str, &str); 3] = [
    ("HKLM", UNINSTALL),
    ("HKLM", UNINSTALL_32),
    ("HKCU", UNINSTALL),
];

/// One Apps & Features entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The full key, like `HKCU\Software\...\Uninstall\{id}`.
    pub key: String,
    pub name: Option<String>,
    pub version: Option<String>,
    pub uninstall: Option<String>,
    pub quiet_uninstall: Option<String>,
    pub install_location: Option<String>,
    pub display_icon: Option<String>,
    /// Hidden from Apps & Features: a component of something else.
    pub system: bool,
}

impl Entry {
    /// The last segment of the key, which is the product code for an MSI.
    #[must_use]
    pub fn id(&self) -> &str {
        self.key.rsplit('\\').next().unwrap_or_default()
    }

    /// Whether the entry lives in the machine-wide hive, whose uninstall needs admin.
    #[must_use]
    pub fn is_machine_wide(&self) -> bool {
        self.key.starts_with("HKLM\\")
    }

    /// The program's own executable, when the entry's icon points at one.
    #[must_use]
    pub fn program(&self) -> Option<PathBuf> {
        let icon = self.display_icon.as_deref()?;
        let icon = icon.split_once(',').map_or(icon, |(path, _)| path);
        let path = PathBuf::from(icon.trim().trim_matches('"'));
        let is_exe = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        (is_exe && path.is_absolute()).then_some(path)
    }

    /// The folder the program is installed in.
    ///
    /// Read from `InstallLocation`, or else from where its icon or uninstaller lives. It has to
    /// hold the program or its uninstaller. A folder that holds other programs too, like
    /// `Program Files`, `AppData\Local` or `System32`, never counts.
    #[must_use]
    pub fn folder(&self) -> Option<PathBuf> {
        let program = self.program();
        let uninstaller = self
            .uninstall
            .as_deref()
            .map(|command| PathBuf::from(super::split_command(command).0));
        let folder = self
            .install_location
            .as_deref()
            .map(|location| PathBuf::from(location.trim_matches('"')))
            .or_else(|| program.as_deref()?.parent().map(Path::to_path_buf))
            .or_else(|| uninstaller.as_deref()?.parent().map(Path::to_path_buf))?;
        let inside = |file: Option<&Path>| {
            file.is_some_and(|file| super::folded(file).starts_with(super::folded(&folder)))
        };
        let holds = inside(program.as_deref()) || inside(uninstaller.as_deref());
        (holds && own_folder(&folder)).then_some(folder)
    }

    const fn visible(&self) -> bool {
        !self.system && self.name.is_some()
    }
}

/// Whether a folder plausibly belongs to one program: two levels deep at least, outside the
/// Windows folder, and not one of the folders every program shares.
fn own_folder(folder: &Path) -> bool {
    use std::path::Component;
    let depth = folder
        .components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .count();
    let folder = super::folded(folder);
    let windows = std::env::var_os("SystemRoot").map(|root| super::folded(Path::new(&root)));
    folder.is_absolute()
        && depth >= 2
        && !windows.is_some_and(|root| folder.starts_with(root))
        && !shared_folders().contains(&folder)
}

/// The folders many programs install into, like `Program Files` and the user's `AppData`.
fn shared_folders() -> Vec<PathBuf> {
    const VARIABLES: [&str; 11] = [
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "CommonProgramFiles",
        "CommonProgramFiles(x86)",
        "CommonProgramW6432",
        "ProgramData",
        "PUBLIC",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
    ];
    let mut shared: Vec<PathBuf> = VARIABLES
        .iter()
        .filter_map(|name| std::env::var_os(name).map(PathBuf::from))
        .collect();
    if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        let data = profile.join("AppData");
        shared.extend(["Local", "LocalLow", "Roaming"].map(|part| data.join(part)));
        shared.push(data.join("Local").join("Programs"));
        shared.push(data);
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        shared.push(local.join("Programs"));
    }
    shared.iter().map(|path| super::folded(path)).collect()
}

fn hive(name: &str) -> Option<&'static Key> {
    match name {
        "HKLM" => Some(LOCAL_MACHINE),
        "HKCU" => Some(CURRENT_USER),
        _ => None,
    }
}

fn read_entry(key: &Key, full: String) -> Entry {
    let text = |value: &str| {
        key.get_string(value)
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    };
    Entry {
        name: text("DisplayName"),
        version: text("DisplayVersion"),
        uninstall: text("UninstallString"),
        quiet_uninstall: text("QuietUninstallString"),
        install_location: text("InstallLocation"),
        display_icon: text("DisplayIcon"),
        system: key.get_u32("SystemComponent").is_ok_and(|flag| flag == 1),
        key: full,
    }
}

/// Every entry, keyed by its full key.
#[must_use]
pub fn snapshot() -> HashMap<String, Entry> {
    let mut entries = HashMap::new();
    for (hive_name, path) in ROOTS {
        let Some(root) = hive(hive_name).and_then(|hive| hive.open(path).ok()) else {
            continue;
        };
        let Ok(names) = root.keys() else {
            continue;
        };
        for name in names {
            let Ok(key) = root.open(&name) else {
                continue;
            };
            let full = format!(r"{hive_name}\{path}\{name}");
            entries.insert(full.clone(), read_entry(&key, full));
        }
    }
    entries
}

/// The entry at a full key, if it is still there.
#[must_use]
pub fn read(full: &str) -> Option<Entry> {
    let (hive_name, path) = full.split_once('\\')?;
    let key = hive(hive_name)?.open(path).ok()?;
    Some(read_entry(&key, full.to_owned()))
}

/// The entry a program sits under before an install runs: the one recorded last time, or else
/// the one whose name matches the dependency.
#[must_use]
pub fn existing(
    name: &str,
    entries: &HashMap<String, Entry>,
    previous: Option<&str>,
) -> Option<Entry> {
    if let Some(entry) = previous.and_then(|key| entries.get(key)) {
        return Some(entry.clone());
    }
    best_match(name, visible(entries))
}

/// The entry an install created or rewrote, or `None` when vendor cannot be sure.
///
/// The entry recorded last time stands while it is still there, changed or not, since installers
/// often bundle others that rewrite their own entries. Otherwise a changed entry counts only when
/// its name matches the dependency or its key is new. A lone new entry is refused when another
/// entry carries the dependency's name, since that one is likelier the program. Anything else is
/// ambiguous and picks nothing, so vendor never tracks a program it merely guessed at.
#[must_use]
pub fn pick(
    name: &str,
    before: &HashMap<String, Entry>,
    after: &HashMap<String, Entry>,
    previous: Option<&str>,
) -> Option<Entry> {
    if let Some(entry) = previous.and_then(|key| after.get(key)) {
        return Some(entry.clone());
    }
    let changed: Vec<&Entry> = visible(after)
        .into_iter()
        .filter(|entry| before.get(&entry.key) != Some(*entry))
        .collect();
    if let Some(entry) = best_match(name, changed.clone()) {
        return Some(entry);
    }
    let new: Vec<&Entry> = changed
        .into_iter()
        .filter(|entry| !before.contains_key(&entry.key))
        .collect();
    let [only] = new.as_slice() else {
        return None;
    };
    best_match(name, visible(after))
        .is_none()
        .then(|| (*only).clone())
}

/// The entries Apps & Features shows, in key order.
fn visible(entries: &HashMap<String, Entry>) -> Vec<&Entry> {
    let mut shown: Vec<&Entry> = entries.values().filter(|entry| entry.visible()).collect();
    shown.sort_by(|a, b| a.key.cmp(&b.key));
    shown
}

/// The entry whose display name contains the dependency's name, compared on letters and digits
/// only. The closest wins, so an exact name beats a longer one, and a tie goes to the first key.
fn best_match(name: &str, entries: Vec<&Entry>) -> Option<Entry> {
    let wanted = squash(name);
    if wanted.len() < 3 {
        return None;
    }
    entries
        .into_iter()
        .filter_map(|entry| {
            let display = squash(entry.name.as_deref()?);
            display
                .contains(&wanted)
                .then(|| (display.len() - wanted.len(), entry))
        })
        .min_by_key(|(gap, _)| *gap)
        .map(|(_, entry)| entry.clone())
}

fn squash(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{Entry, pick};

    fn entry(key: &str, name: &str, version: &str) -> Entry {
        Entry {
            key: key.to_owned(),
            name: Some(name.to_owned()),
            version: Some(version.to_owned()),
            uninstall: Some("u.exe".to_owned()),
            quiet_uninstall: None,
            install_location: None,
            display_icon: None,
            system: false,
        }
    }

    fn map(entries: &[Entry]) -> HashMap<String, Entry> {
        entries.iter().map(|e| (e.key.clone(), e.clone())).collect()
    }

    #[test]
    fn the_folder_comes_from_the_location_or_else_the_icon() {
        let mut qbittorrent = entry(r"HKLM\x\qBittorrent", "qBittorrent", "5.3.0");
        qbittorrent.display_icon =
            Some(r#""C:\Program Files\qBittorrent\qbittorrent.exe",0"#.to_owned());
        assert_eq!(
            qbittorrent.program(),
            Some(r"C:\Program Files\qBittorrent\qbittorrent.exe".into())
        );
        assert_eq!(
            qbittorrent.folder(),
            Some(r"C:\Program Files\qBittorrent".into())
        );
        qbittorrent.install_location = Some(r"C:\Program Files\qBittorrent\".to_owned());
        assert_eq!(
            qbittorrent.folder(),
            Some(r"C:\Program Files\qBittorrent\".into())
        );
    }

    #[test]
    fn a_shared_folder_is_never_the_install_folder() {
        let mut shared = entry(r"HKLM\x\{1}", "Tool", "1");
        shared.display_icon = Some(r"C:\Windows\System32\msiexec.exe,0".to_owned());
        assert_eq!(shared.folder(), None);
        shared.install_location = Some(r"C:\Program Files\".to_owned());
        assert_eq!(shared.folder(), None);

        // Some Squirrel installers name the whole of `AppData\Local`.
        let local = std::env::var("LOCALAPPDATA").unwrap();
        let mut squirrel = entry(r"HKCU\x\app", "App", "1");
        squirrel.display_icon = Some(format!(r"{local}\app\app.exe"));
        squirrel.install_location = Some(local.clone());
        assert_eq!(squirrel.folder(), None);
        squirrel.install_location = Some(format!(r"{local}\app\"));
        assert!(squirrel.folder().is_some());

        // A location that holds neither the program nor its uninstaller is someone else's.
        squirrel.install_location = Some(r"D:\Tools\Other".to_owned());
        assert_eq!(squirrel.folder(), None);
    }

    #[test]
    fn a_new_entry_is_what_was_installed() {
        let other = entry(r"HKLM\x\Git", "Git", "2.0");
        let before = map(std::slice::from_ref(&other));
        let after = map(&[other, entry(r"HKCU\x\WizTree_is1", "WizTree 4.34", "4.34")]);
        assert_eq!(
            pick("wiztree", &before, &after, None).unwrap().key,
            r"HKCU\x\WizTree_is1"
        );
    }

    #[test]
    fn an_upgrade_is_found_by_its_changed_version() {
        let before = map(&[entry(r"HKLM\x\qBittorrent", "qBittorrent", "5.3.0")]);
        let after = map(&[entry(r"HKLM\x\qBittorrent", "qBittorrent", "5.3.1")]);
        assert_eq!(
            pick("qbittorrent", &before, &after, None)
                .unwrap()
                .version
                .as_deref(),
            Some("5.3.1")
        );
    }

    #[test]
    fn among_several_changes_the_name_decides() {
        let after = map(&[
            entry(r"HKLM\x\{VC}", "Microsoft Visual C++ Redistributable", "14"),
            entry(r"HKLM\x\{AB}", "Audio Bartender", "1.2.0"),
        ]);
        assert_eq!(
            pick("Audio-Bartender", &HashMap::new(), &after, None)
                .unwrap()
                .key,
            r"HKLM\x\{AB}"
        );
    }

    #[test]
    fn a_reinstall_keeps_the_recorded_entry_and_hidden_entries_never_count() {
        let mut hidden = entry(r"HKLM\x\part", "Part", "1");
        hidden.system = true;
        let same = map(&[entry(r"HKLM\x\app", "App", "1"), hidden.clone()]);
        assert_eq!(
            pick("zzz", &same, &same, Some(r"HKLM\x\app")).unwrap().key,
            r"HKLM\x\app"
        );
        let after = map(&[hidden]);
        assert_eq!(pick("part", &HashMap::new(), &after, None), None);
    }

    #[test]
    fn a_bundled_redistributable_never_replaces_the_recorded_entry() {
        let app = entry(r"HKLM\x\app", "App", "1");
        let redist = |version| entry(r"HKLM\x\{VC}", "Visual C++ Redistributable", version);
        let before = map(&[app.clone(), redist("14.1")]);
        let after = map(&[app, redist("14.2")]);
        assert_eq!(
            pick("zzz", &before, &after, Some(r"HKLM\x\app"))
                .unwrap()
                .key,
            r"HKLM\x\app"
        );
        // With nothing recorded, an unrelated update is no evidence at all.
        assert_eq!(pick("zzz", &before, &after, None), None);
    }

    #[test]
    fn an_ambiguous_install_picks_nothing() {
        let after = map(&[
            entry(r"HKLM\x\{A}", "Alpha", "1"),
            entry(r"HKLM\x\{B}", "Beta", "1"),
        ]);
        assert_eq!(pick("gamma", &HashMap::new(), &after, None), None);

        // A reinstall that changed nothing is not attributed by name.
        let same = map(&[entry(r"HKLM\x\Gamma", "Gamma", "1")]);
        assert_eq!(pick("gamma", &same, &same, None), None);

        // A lone new entry while the named program sits unchanged is likelier a bundled extra.
        let mut after = same.clone();
        after.extend(map(&[entry(r"HKLM\x\{VC}", "Redistributable", "14")]));
        assert_eq!(pick("gamma", &same, &after, None), None);
    }

    #[test]
    fn a_shorter_name_inside_the_dependency_name_never_matches() {
        use super::existing;
        let git = entry(r"HKLM\x\Git_is1", "Git", "2.47");
        let entries = map(&[
            git.clone(),
            entry(r"HKLM\x\{GHD}", "GitHub CLI Desktop Helper", "1"),
            entry(r"HKLM\x\{GH}", "GitHub CLI", "2.60"),
        ]);
        assert_eq!(
            existing("github-cli", &entries, None).unwrap().key,
            r"HKLM\x\{GH}"
        );
        assert_eq!(existing("github-cli", &map(&[git]), None), None);
    }
}
