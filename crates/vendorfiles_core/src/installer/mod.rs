//! Installers: downloads that are run rather than kept.
//!
//! A dependency whose `install` key names an installer downloads exactly one file into a staging folder, runs it
//! silently, and records what it installed in the lockfile. The installer itself is thrown away,
//! and nothing is written into the dependency folder for it, so a `setup.exe` never lands on
//! `PATH`.
//!
//! Running installers is Windows-only for now. Detection is plain byte sniffing and works
//! anywhere, which is what lets the config be checked on every platform.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Result, VendorError};
use crate::ownership::{Owner, Record};

mod detect;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod package;
#[cfg(windows)]
mod windows;

pub use detect::{detect, msix_family};

/// The installer technologies vendor knows how to run silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallerKind {
    /// Nullsoft (NSIS): `/S`.
    Nsis,
    /// Inno Setup: `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP-`.
    Inno,
    /// Windows Installer, run through `msiexec`.
    Msi,
    /// An MSIX or `AppX` package, or a bundle of them.
    Msix,
    /// Any other executable. It runs with exactly the `args` the entry gives it.
    Exe,
    /// A Linux `.deb` or `.rpm`, which the system's package manager installs.
    Package,
}

impl InstallerKind {
    /// The name the config uses for this kind.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nsis => "nsis",
            Self::Inno => "inno",
            Self::Msi => "msi",
            Self::Msix => "msix",
            Self::Exe => "exe",
            Self::Package => "package",
        }
    }
}

impl std::fmt::Display for InstallerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Who an install is for. Left unset, the installer decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// The current user only, with no admin rights where the installer allows it.
    User,
    /// Every user of the machine. Needs admin, so Windows asks through UAC.
    Machine,
}

/// The config's `install` key: where the downloaded files go instead of the vendor folder.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum InstallKey {
    /// `install: true` is `install: installer`, and `install: false` installs nothing.
    Bool(bool),
    /// `install: installer` runs the file as whatever installer it turns out to be, and
    /// `install: font` installs the files as fonts.
    Word(Word),
    /// `install: inno` names the installer's type outright.
    Kind(InstallerKind),
    /// `install: { type, args, scope, relaunch }`.
    Options(InstallerOptions),
}

/// The words `install` takes: `installer`, which leaves the installer's type to detection, and
/// `font`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Word {
    Installer,
    Font,
}

impl InstallKey {
    /// Whether this key installs the files as fonts.
    #[must_use]
    pub const fn is_font(&self) -> bool {
        matches!(self, Self::Word(Word::Font))
    }

    /// The shortest value that writes this key back to a config.
    #[must_use]
    pub fn as_value(&self) -> serde_json::Value {
        match self {
            Self::Bool(false) => serde_json::Value::Bool(false),
            Self::Word(Word::Font) => serde_json::Value::String("font".to_owned()),
            _ => self.options().unwrap_or_default().as_key(),
        }
    }

    /// The installer this key runs, if it runs one.
    #[must_use]
    pub fn options(&self) -> Option<InstallerOptions> {
        match self {
            Self::Bool(true) | Self::Word(Word::Installer) => Some(InstallerOptions::default()),
            Self::Bool(false) | Self::Word(Word::Font) => None,
            Self::Kind(kind) => Some(InstallerOptions {
                kind: Some(*kind),
                ..InstallerOptions::default()
            }),
            Self::Options(options) => Some(options.clone()),
        }
    }
}

/// How to run one installer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstallerOptions {
    /// The installer's technology. Unset means detect it from the file.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<InstallerKind>,
    /// Extra arguments, passed after the silent switches exactly as written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Who the install is for. Unset leaves it to the installer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    /// Close the program if it is running, and start it again once the install ends. Unset
    /// follows `vendorConfig.relaunchPrograms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relaunch: Option<bool>,
}

impl InstallerOptions {
    /// The shortest `install` value that asks for these options, for writing back to a config.
    #[must_use]
    pub fn as_key(&self) -> serde_json::Value {
        match self {
            Self {
                kind: None,
                args,
                scope: None,
                relaunch: None,
            } if args.is_empty() => serde_json::Value::Bool(true),
            Self {
                kind: Some(kind),
                args,
                scope: None,
                relaunch: None,
            } if args.is_empty() => serde_json::Value::String(kind.name().to_owned()),
            full => serde_json::to_value(full).unwrap_or(serde_json::Value::Bool(true)),
        }
    }
}

/// What an installer left behind, as the lockfile records it.
///
/// The uninstall command is not stored. It is read from the registry when it is needed, since
/// every upgrade may rewrite it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Installed {
    #[serde(rename = "type")]
    pub kind: InstallerKind,
    /// The Apps & Features entry the install created, like `HKCU\...\Uninstall\{id}`.
    #[serde(
        rename = "uninstallKey",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub uninstall_key: Option<String>,
    /// The name Apps & Features shows. For a Linux package, the manager that installed it.
    #[serde(
        rename = "displayName",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<String>,
    /// An MSIX package's family name, like `28488.ImageGlass_8wekyb3d8bbwe`. Builds before the
    /// family was recorded wrote the identity name alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

/// What running an installer produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub installed: Installed,
    /// The installer reported that a restart is needed to finish.
    pub reboot: bool,
    /// Whether the installer ran. It does not when the release is already installed.
    pub ran: bool,
    /// Whether the program was on the machine before this install. vendor does not take
    /// ownership of a program it only upgraded.
    pub preexisting: bool,
}

impl Installed {
    /// Whether the record names something to look up: an Apps & Features key or a package.
    #[must_use]
    pub const fn is_tracked(&self) -> bool {
        self.uninstall_key.is_some() || self.package.is_some()
    }

    /// The name to show for the program: a Linux package's own name, else the Apps & Features
    /// name or the MSIX package.
    #[must_use]
    pub fn shown(&self) -> Option<&str> {
        if self.kind == InstallerKind::Package {
            return self.package.as_deref();
        }
        self.display_name.as_deref().or(self.package.as_deref())
    }
}

/// Runs the installer at `path` silently and works out what it installed. Blocking.
///
/// `name` is the dependency's name, used to recognise the program among the Apps & Features
/// entries. `version` is the release being installed. A release that is already installed is
/// recorded without running anything, unless `reinstall` is set. `previous` is what the last
/// install recorded, which an upgrade usually reuses.
///
/// # Errors
///
/// Returns [`VendorError::NotAnInstaller`] when the type cannot be detected,
/// [`VendorError::InstallerBlocked`] when the program is running and `relaunch` is off,
/// [`VendorError::InstallerFailed`] for a failing exit code,
/// [`VendorError::InstallerError`] when the program is left at its old version,
/// [`VendorError::InstallerDeclined`] when the UAC prompt was refused, or
/// [`VendorError::InstallersUnsupported`] off Windows.
pub fn install(
    name: &str,
    path: &Path,
    version: &str,
    reinstall: bool,
    options: &InstallerOptions,
    previous: Option<&Installed>,
) -> Result<Outcome> {
    let kind = match options.kind {
        Some(kind) => kind,
        None => detect(path)?.ok_or_else(|| VendorError::NotAnInstaller {
            file: file_name(path),
        })?,
    };
    if kind == InstallerKind::Package {
        #[cfg(target_os = "linux")]
        return package::install(path, reinstall);
        #[cfg(not(target_os = "linux"))]
        return Err(VendorError::PackagesUnsupported);
    }
    #[cfg(windows)]
    {
        windows::install(name, path, version, reinstall, kind, options, previous)
    }
    #[cfg(not(windows))]
    {
        let _ = (name, version, reinstall, kind, previous);
        Err(VendorError::InstallersUnsupported)
    }
}

/// Whether a version a program reports is the release's version.
///
/// Compares the numbers only, so `v5.3.1` and `5.3.1.0` both match the release `release-5.3.1`.
/// `None` when the release has no numbers to compare, or when it may be the same version written
/// without dots, as `730` is for `7.30.0`.
#[must_use]
pub fn is_release_version(found: &str, release: &str) -> Option<bool> {
    // Normalize packaging conventions only for comparison. Downloads still use the raw tag.
    let release = release.replace(".windows.", ".").replace('_', ".");
    let release = numbers(crate::template::version_token(&release));
    if release.is_empty() {
        return None;
    }
    let found = numbers(&found.replace(".windows.", ".").replace('_', "."));
    if let [undotted] = release[..]
        && is_without_dots(undotted, &found)
    {
        return None;
    }
    let width = release.len().max(found.len());
    let part = |list: &[u64], index: usize| list.get(index).copied().unwrap_or(0);
    Some((0..width).all(|index| part(&release, index) == part(&found, index)))
}

/// Whether `number` is the parts of `version` run together, like `730` for `7.30.0` or `701` for
/// `7.1.0`. Trailing zero parts may be left out, and a part may be padded to two digits.
fn is_without_dots(number: u64, version: &[u64]) -> bool {
    (2..=version.len())
        .filter(|&kept| version[kept..].iter().all(|&part| part == 0))
        .any(|kept| {
            [1, 2].into_iter().any(|digits| {
                let parts: Vec<String> = version[..kept]
                    .iter()
                    .map(|part| format!("{part:0digits$}"))
                    .collect();
                parts.concat().parse() == Ok(number)
            })
        })
}

/// The first dotted run of numbers in `text`, like `[5, 3, 1]` in `v5.3.1-beta`.
fn numbers(text: &str) -> Vec<u64> {
    let start = text
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(text.len());
    let run = &text[start..];
    let end = run
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(run.len());
    run[..end]
        .split('.')
        .map_while(|part| part.parse().ok())
        .collect()
}

/// Whether what an install recorded is still on the machine.
///
/// An entry with nothing to look up counts as present, since there is no evidence otherwise.
/// A record from another system counts as present, since it cannot be looked up here.
#[must_use]
pub fn is_present(installed: &Installed) -> bool {
    if !runs_here(installed.kind) {
        return true;
    }
    #[cfg(windows)]
    {
        windows::is_present(installed)
    }
    #[cfg(not(windows))]
    {
        package::is_present(installed)
    }
}

/// Whether installers of `kind` run on this system: Linux packages on Linux, the rest on Windows.
#[must_use]
#[allow(
    clippy::needless_bool,
    clippy::if_same_then_else,
    reason = "each branch is a platform constant"
)]
pub const fn runs_here(kind: InstallerKind) -> bool {
    if matches!(kind, InstallerKind::Package) {
        cfg!(target_os = "linux")
    } else {
        cfg!(windows)
    }
}

/// Records whether vendor owns what an install produced, and returns that. Blocking.
///
/// vendor owns a program it installed fresh, and keeps owning one it installed before. A program
/// it found installed, or only upgraded, stays the user's.
///
/// # Errors
///
/// An I/O error when the local record cannot be written.
pub fn record(config: &Path, name: &str, outcome: &Outcome) -> Result<bool> {
    Owner::new(config, name)?.update(|record| claim(record, outcome))
}

fn claim(record: &mut Record, outcome: &Outcome) -> bool {
    let owned = record.owns(&outcome.installed) || (outcome.ran && !outcome.preexisting);
    let owned = owned && outcome.installed.is_tracked();
    record.installed = owned.then(|| outcome.installed.clone());
    owned
}

/// Whether this machine's record says vendor installed `installed` for this dependency.
pub async fn owns(config: &Path, name: &str, installed: &Installed) -> bool {
    let (config, name, installed) = (config.to_owned(), name.to_owned(), installed.clone());
    tokio::task::spawn_blocking(move || {
        Owner::new(&config, &name).is_ok_and(|owner| owner.load().owns(&installed))
    })
    .await
    .unwrap_or(false)
}

/// What [`uninstall`] did with a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    /// Its uninstaller ran and it is gone.
    Removed,
    /// It stays installed, and vendor no longer tracks it. The note says why, when the user
    /// asked for it to go.
    Forgotten(Option<String>),
}

/// Removes the program an install recorded, when vendor installed it on this machine.
///
/// This machine's ownership record has to name the program for this dependency. With `keep`, or
/// without that record, the program stays and vendor only forgets it. A lockfile alone never runs
/// an uninstaller, since it can come from another machine.
///
/// # Errors
///
/// Returns [`VendorError::UninstallFailed`] when the uninstaller fails or the program is still
/// there afterwards, [`VendorError::InstallerDeclined`] when the UAC prompt was refused, or
/// [`VendorError::PackageManagerFailed`] when a package manager fails.
pub async fn uninstall(
    config: &Path,
    name: &str,
    installed: Installed,
    keep: bool,
) -> Result<Removal> {
    let owner = Owner::new(config, name)?;
    let name = name.to_owned();
    crate::blocking(move || uninstall_with(&owner, &name, &installed, keep, remove)).await?
}

fn uninstall_with(
    owner: &Owner,
    name: &str,
    installed: &Installed,
    keep: bool,
    remove: impl FnOnce(&str, &Installed) -> Result<()>,
) -> Result<Removal> {
    let mut record = owner.load();
    let ours = record.owns(installed);
    let shown = installed.shown().unwrap_or(name);
    let note = if keep {
        None
    } else if !runs_here(installed.kind) {
        Some(format!(
            "Leaving {shown} alone because another system installed it, so vendor only forgets it here"
        ))
    } else if !ours {
        Some(format!(
            "Leaving {shown} installed because vendor has no record of installing it from this config on this machine"
        ))
    } else {
        remove(name, installed)?;
        None
    };
    if ours {
        record.installed = None;
        owner.save(&record)?;
    }
    Ok(if ours && !keep && note.is_none() {
        Removal::Removed
    } else {
        Removal::Forgotten(note)
    })
}

/// Runs the uninstaller for `installed` and waits until it is gone. Blocking.
fn remove(name: &str, installed: &Installed) -> Result<()> {
    #[cfg(windows)]
    {
        windows::uninstall(name, installed)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        package::remove(installed)
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::{InstallKey, InstallerKind, InstallerOptions, Scope};

    fn key(json: &str) -> InstallKey {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn every_form_of_the_key_parses() {
        assert_eq!(
            key(r#""installer""#).options(),
            Some(InstallerOptions::default())
        );
        assert_eq!(key("true").options(), Some(InstallerOptions::default()));
        assert_eq!(key("true").as_value(), serde_json::json!(true));
        assert_eq!(key(r#""installer""#).as_value(), serde_json::json!(true));
        assert_eq!(key("false").options(), None);
        assert_eq!(key("false").as_value(), serde_json::json!(false));
        assert_eq!(
            key(r#""inno""#).options().unwrap().kind,
            Some(InstallerKind::Inno)
        );
        let full = key(r#"{"type":"msi","args":["A=1"],"scope":"user"}"#)
            .options()
            .unwrap();
        assert_eq!(full.kind, Some(InstallerKind::Msi));
        assert_eq!(full.args, ["A=1"]);
        assert_eq!(full.scope, Some(Scope::User));
    }

    #[test]
    fn relaunch_needs_the_full_form_and_round_trips() {
        let options = key(r#"{"relaunch":true}"#).options().unwrap();
        assert_eq!(options.relaunch, Some(true));
        assert_eq!(options.as_key(), serde_json::json!({ "relaunch": true }));
        assert_eq!(
            InstallerOptions::default().as_key(),
            serde_json::json!(true)
        );
    }

    #[test]
    fn a_reported_version_matches_the_release_on_its_numbers() {
        use super::is_release_version;
        assert_eq!(is_release_version("5.3.1.0", "release-5.3.1"), Some(true));
        assert_eq!(is_release_version("v5.3.1", "release-5.3.1"), Some(true));
        assert_eq!(is_release_version("5.3.0.0", "release-5.3.1"), Some(false));
        assert_eq!(is_release_version("5.3.1.2", "v5.3.1"), Some(false));
        assert_eq!(is_release_version("1.0", "nightly"), None);
        assert_eq!(is_release_version("4.34.0.0", "4_34"), Some(true));
        assert_eq!(is_release_version("4.33", "4_34"), Some(false));
        assert_eq!(
            is_release_version("2.55.0.5", "v2.55.0.windows.5"),
            Some(true)
        );
        assert_eq!(
            is_release_version("2.55.0.4", "v2.55.0.windows.5"),
            Some(false)
        );
    }

    #[test]
    fn a_release_without_dots_is_never_called_another_version_of_itself() {
        use super::is_release_version;
        assert_eq!(is_release_version("7.30.0", "730"), None);
        assert_eq!(is_release_version("7.30.0.0", "730"), None);
        assert_eq!(is_release_version("7.1.0", "701"), None);
        assert_eq!(is_release_version("7.23.0", "730"), Some(false));
        assert_eq!(is_release_version("730.0", "730"), Some(true));
        assert_eq!(is_release_version("22.5", "v23"), Some(false));
        assert_eq!(is_release_version("7.30.0", "7.30"), Some(true));
    }

    #[test]
    fn an_unknown_type_or_field_is_refused() {
        assert!(serde_json::from_str::<InstallKey>(r#""wix""#).is_err());
        assert!(serde_json::from_str::<InstallKey>(r#"{"silent":true}"#).is_err());
        let font: InstallKey = serde_json::from_str(r#""font""#).unwrap();
        assert!(font.is_font() && font.options().is_none());
        assert_eq!(font.as_value(), serde_json::json!("font"));
    }

    fn nsis(key: &str) -> super::Installed {
        super::Installed {
            kind: InstallerKind::Nsis,
            uninstall_key: Some(key.to_owned()),
            display_name: Some("App".to_owned()),
            package: None,
        }
    }

    #[test]
    fn vendor_owns_only_what_it_installed_fresh_or_owned_before() {
        use super::{Outcome, claim};
        use crate::ownership::Record;
        let outcome = |ran, preexisting| Outcome {
            installed: nsis(r"HKCU\x\App"),
            reboot: false,
            ran,
            preexisting,
        };
        let mut record = Record::default();
        assert!(!claim(&mut record, &outcome(false, true)), "adopted");
        assert!(!claim(&mut record, &outcome(true, true)), "upgraded");
        assert_eq!(record.installed, None);
        assert!(claim(&mut record, &outcome(true, false)), "installed");
        assert!(claim(&mut record, &outcome(true, true)), "upgraded its own");
        assert!(claim(&mut record, &outcome(false, true)), "already current");
        let untracked = Outcome {
            installed: super::Installed {
                uninstall_key: None,
                ..nsis("")
            },
            ..outcome(true, false)
        };
        assert!(!claim(&mut record, &untracked));
        assert_eq!(record.installed, None);
    }

    #[test]
    fn only_a_matching_local_record_runs_the_uninstaller() {
        use super::{Removal, uninstall_with};
        use crate::ownership::Owner;
        let folder = tempfile::tempdir().unwrap();
        let owner = Owner::at(folder.path().join("record.json"));
        let app = nsis(r"HKCU\x\App");
        let ran = std::cell::Cell::new(0);
        let remove = |_: &str, _: &super::Installed| {
            ran.set(ran.get() + 1);
            Ok(())
        };

        // A lockfile alone, as a cloned project brings one.
        let removal = uninstall_with(&owner, "app", &app, false, remove).unwrap();
        assert!(
            matches!(&removal, Removal::Forgotten(Some(note)) if note.contains("no record")
                || note.contains("another system")),
            "{removal:?}"
        );
        owner
            .update(|record| record.installed = Some(nsis(r"HKCU\x\Other")))
            .unwrap();
        uninstall_with(&owner, "app", &app, false, remove).unwrap();
        assert_eq!(ran.get(), 0);

        owner
            .update(|record| record.installed = Some(app.clone()))
            .unwrap();
        let removal = uninstall_with(&owner, "app", &app, false, remove).unwrap();
        if super::runs_here(app.kind) {
            assert_eq!(removal, Removal::Removed);
            assert_eq!(ran.get(), 1);
        }
        assert_eq!(owner.load().installed, None);
    }

    #[test]
    fn a_record_from_another_system_is_forgotten_with_a_note() {
        use super::{Removal, uninstall_with};
        use crate::ownership::Owner;
        let folder = tempfile::tempdir().unwrap();
        let owner = Owner::at(folder.path().join("record.json"));
        let foreign = if cfg!(windows) {
            super::Installed {
                kind: InstallerKind::Package,
                uninstall_key: None,
                display_name: Some("apt".to_owned()),
                package: Some("gh".to_owned()),
            }
        } else {
            nsis(r"HKCU\x\App")
        };
        let removal = uninstall_with(&owner, "gh", &foreign, false, |_, _| {
            panic!("nothing runs for another system's record")
        })
        .unwrap();
        assert!(
            matches!(&removal, Removal::Forgotten(Some(note)) if note.contains("another system")),
            "{removal:?}"
        );
        assert!(super::is_present(&foreign));
    }
}
