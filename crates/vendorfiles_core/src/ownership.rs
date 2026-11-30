//! What vendor itself put on this machine, per workspace dependency.
//!
//! A lockfile travels with its project, so it says what was installed somewhere, not what vendor
//! installed here. Before anything destructive outside the dependency folder - running an
//! uninstaller, removing a system package, deleting a Start-menu shortcut, unregistering a font -
//! vendor checks this machine's record instead.
//!
//! Each record is one small JSON file in vendor's local state folder, named by
//! [`ownership_key`]: a hash of the canonical config path and the dependency's name. Moving or
//! renaming the workspace therefore loses its records, and vendor then leaves those things alone.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, VendorError};
use crate::installer::Installed;

/// What vendor put on this machine for one dependency.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Record {
    /// The program an installer added, when vendor ran that install itself. A program vendor
    /// found already installed, or upgraded in place, is not listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<Installed>,
    /// The menu shortcuts written, by file name in the menu folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shortcuts: Vec<String>,
    /// The fonts registered, by full path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fonts: Vec<PathBuf>,
    /// A hash of what the user trusted this dependency of a config that is not their own to do.
    /// See [`crate::trust`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted: Option<String>,
}

impl Record {
    /// Whether the record lists the program `installed` names.
    #[must_use]
    pub fn owns(&self, installed: &Installed) -> bool {
        self.installed
            .as_ref()
            .is_some_and(|owned| same_program(owned, installed))
    }
}

/// Whether two install records name the same program: the same Apps & Features key, or the same
/// package. The display name may change between versions.
#[must_use]
pub fn same_program(a: &Installed, b: &Installed) -> bool {
    a.kind == b.kind
        && a.uninstall_key == b.uninstall_key
        && a.package == b.package
        && a.is_tracked()
}

/// The key that names a dependency's records: a SHA-256 of the canonical config path and the
/// dependency's name.
///
/// Canonical, so a workspace reached through a symlink or spelled another way keys the same.
#[must_use]
pub fn ownership_key(config: &Path, name: &str) -> String {
    use sha2::{Digest, Sha256};

    let config = std::fs::canonicalize(config)
        .or_else(|_| std::path::absolute(config))
        .unwrap_or_else(|_| config.to_path_buf());
    let mut digest = Sha256::new();
    digest.update(config.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(name);
    format!("{:x}", digest.finalize())
}

/// The folder vendor keeps its local state in. `VENDOR_STATE_DIR` replaces it, for tests.
fn state_folder() -> Result<PathBuf> {
    if let Some(folder) = std::env::var_os("VENDOR_STATE_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(folder);
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| PathBuf::from(crate::fsx::expand_home("~/AppData/Local")))
    } else {
        crate::fsx::xdg_folder("XDG_STATE_HOME", "~/.local/state")
    };
    if !base.is_absolute() {
        return Err(std::io::Error::other("could not locate vendor's local state folder").into());
    }
    Ok(base.join("vendorfiles"))
}

/// One dependency's record file.
#[derive(Debug, Clone)]
pub struct Owner {
    path: PathBuf,
    /// Where an earlier build recorded a Linux package, as a bare [`Installed`].
    legacy: Option<PathBuf>,
}

impl Owner {
    /// The record of dependency `name` of the config at `config`.
    ///
    /// # Errors
    ///
    /// An I/O error when there is no local state folder to keep records in.
    pub fn new(config: &Path, name: &str) -> Result<Self> {
        let state = state_folder()?;
        let key = ownership_key(config, name);
        Ok(Self {
            path: state.join("owned").join(format!("{key}.json")),
            legacy: Some(state.join("packages").join(format!("{key}.json"))),
        })
    }

    /// A record kept at `path`, for tests.
    #[cfg(test)]
    #[must_use]
    pub const fn at(path: PathBuf) -> Self {
        Self { path, legacy: None }
    }

    /// The record, empty when there is none or it cannot be read.
    #[must_use]
    pub fn load(&self) -> Record {
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        if let Some(text) = read(&self.path) {
            return serde_json::from_str(&text).unwrap_or_default();
        }
        self.legacy
            .as_deref()
            .and_then(read)
            .and_then(|text| serde_json::from_str::<Installed>(&text).ok())
            .map(|installed| Record {
                installed: Some(installed),
                ..Record::default()
            })
            .unwrap_or_default()
    }

    /// Writes `record`, or removes the file when the record is empty.
    ///
    /// # Errors
    ///
    /// An I/O error when the file cannot be written or removed.
    pub fn save(&self, record: &Record) -> Result<()> {
        if let Some(legacy) = &self.legacy {
            remove(legacy)?;
        }
        if *record == Record::default() {
            return remove(&self.path);
        }
        let write = |source| VendorError::WriteFile {
            path: self.path.clone(),
            source,
        };
        let data = serde_json::to_string(record).map_err(|error| VendorError::SerializeConfig {
            path: self.path.display().to_string(),
            message: error.to_string(),
        })?;
        if let Some(folder) = self.path.parent() {
            std::fs::create_dir_all(folder).map_err(write)?;
        }
        let staged = self.path.with_extension("json.tmp");
        std::fs::write(&staged, data)
            .and_then(|()| std::fs::rename(&staged, &self.path))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&staged);
            })
            .map_err(write)
    }

    /// Loads the record, changes it with `change`, and saves it.
    ///
    /// # Errors
    ///
    /// An I/O error when the record cannot be saved.
    pub fn update<T>(&self, change: impl FnOnce(&mut Record) -> T) -> Result<T> {
        let mut record = self.load();
        let result = change(&mut record);
        self.save(&record)?;
        Ok(result)
    }
}

fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(VendorError::WriteFile {
            path: path.to_path_buf(),
            source: error,
        }),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{Owner, Record, ownership_key, same_program};
    use crate::installer::{Installed, InstallerKind};

    fn msi(key: &str, name: &str) -> Installed {
        Installed {
            kind: InstallerKind::Msi,
            uninstall_key: Some(key.to_owned()),
            display_name: Some(name.to_owned()),
            package: None,
        }
    }

    #[test]
    fn a_record_round_trips_and_an_empty_one_leaves_no_file() {
        let folder = tempfile::tempdir().unwrap();
        let owner = Owner::at(folder.path().join("owned").join("x.json"));
        assert_eq!(owner.load(), Record::default());
        owner
            .update(|record| record.installed = Some(msi(r"HKLM\x\{A}", "App")))
            .unwrap();
        assert!(owner.load().owns(&msi(r"HKLM\x\{A}", "App 2")));
        assert!(!owner.load().owns(&msi(r"HKLM\x\{B}", "App")));
        owner.update(|record| record.installed = None).unwrap();
        assert!(!folder.path().join("owned").join("x.json").exists());
    }

    #[test]
    fn an_earlier_builds_package_record_still_counts() {
        let folder = tempfile::tempdir().unwrap();
        let legacy = folder.path().join("packages.json");
        let package = Installed {
            kind: InstallerKind::Package,
            uninstall_key: None,
            display_name: Some("apt".to_owned()),
            package: Some("gh".to_owned()),
        };
        std::fs::write(&legacy, serde_json::to_string(&package).unwrap()).unwrap();
        let owner = Owner {
            path: folder.path().join("owned.json"),
            legacy: Some(legacy.clone()),
        };
        assert!(owner.load().owns(&package));
        owner.update(|_| ()).unwrap();
        assert!(!legacy.exists());
        assert!(owner.load().owns(&package));
    }

    #[test]
    fn a_record_with_nothing_to_look_up_owns_nothing() {
        let empty = Installed {
            kind: InstallerKind::Exe,
            uninstall_key: None,
            display_name: None,
            package: None,
        };
        assert!(!same_program(&empty, &empty));
        assert!(!same_program(
            &msi(r"HKLM\x\{A}", "App"),
            &Installed {
                kind: InstallerKind::Exe,
                ..msi(r"HKLM\x\{A}", "App")
            }
        ));
    }

    #[test]
    fn the_key_is_the_same_however_the_config_is_spelled() {
        let folder = tempfile::tempdir().unwrap();
        let config = folder.path().join("vendor.json");
        std::fs::write(&config, "{}").unwrap();
        let roundabout = folder.path().join(".").join("vendor.json");
        assert_eq!(ownership_key(&config, "a"), ownership_key(&roundabout, "a"));
        assert_ne!(ownership_key(&config, "a"), ownership_key(&config, "b"));
    }
}
