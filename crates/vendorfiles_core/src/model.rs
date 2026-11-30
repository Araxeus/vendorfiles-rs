//! The data model shared by the config file, the lockfile and the install pipeline.
//!
//! Config files are user-authored documents that the reference tool validates late and
//! leniently: a key of the wrong type is ignored until the command that needs it complains.
//! That is reproduced here by deserialising every field through [`de_lenient`], which turns a
//! type mismatch into `None` instead of a hard parse failure, and by keeping validation in
//! [`RawDependency::validate`] where the reference puts it.

mod files;
mod latest;
mod raw;
mod validate;

use files::entry_inputs;
pub use files::{
    Fetch, FileEntry, FileOutput, FileSpec, FileTarget, Placed, expand_url_files,
    files_config_value, flatten_files, map_file_strings,
};
pub use latest::Latest;
pub use raw::{Aliases, DefaultOptions, HashVersionFile, RawDependency};

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::error::{Result, VendorError};
use crate::installer::{InstallKey, InstallerOptions};
use crate::selection::{Selections, is_selection};
use crate::template::browsable_url;
use crate::url_source::UrlSource;

/// `owner`/`name` pair extracted from a GitHub repository URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Repository {
    pub owner: String,
    pub name: String,
}

impl std::fmt::Display for Repository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// Global `vendorConfig` block.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VendorConfig {
    #[serde(rename = "vendorFolder")]
    pub vendor_folder: String,
    /// Folder holding the one `vendor-lock.json` shared by every dependency (`true` is `"."`).
    #[serde(rename = "singleLockfile", default)]
    pub single_lockfile: Option<String>,
    /// Close a running program before its installer runs, and start it again after.
    #[serde(rename = "relaunchPrograms", default)]
    pub relaunch_programs: bool,
}

impl Default for VendorConfig {
    fn default() -> Self {
        Self {
            vendor_folder: "./vendor".to_owned(),
            single_lockfile: None,
            relaunch_programs: false,
        }
    }
}

/// Where a dependency's files come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Repository files and release assets.
    GitHub(Repository),
    /// Plain URLs.
    Url(Box<UrlSource>),
}

/// A dependency with everything the install pipeline needs, owned outright.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Dependency {
    pub name: String,
    pub source: Source,
    /// The GitHub repository URL, or the `url` value. Used for links and the lockfile.
    pub repository: String,
    pub files: Vec<FileEntry>,
    pub version: Option<String>,
    pub hash_version_file: Option<HashVersionFile>,
    pub vendor_folder: Option<String>,
    pub release_regex: Option<String>,
    pub locked: bool,
    /// Where the files go once downloaded.
    pub placement: Placement,
    /// The `shortcut` key as written, for writing the entry back.
    pub shortcut: Option<serde_json::Value>,
    /// Other names a command accepts for this dependency.
    pub aliases: Vec<String>,
}

/// Where a dependency's files go once downloaded, from its `install` key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// Kept in the dependency folder.
    Files {
        /// Installed files to expose as commands at the top of the dependency folder.
        bin: Vec<String>,
        /// Menu shortcuts to write once the files are in place.
        shortcuts: Vec<crate::shortcuts::Shortcut>,
    },
    /// Installed as fonts, in the user font folder unless `vendorFolder` names another.
    Fonts,
    /// Run as an installer, with these options. Its download keeps no files.
    Installer(InstallerOptions),
}

impl Placement {
    /// The installer this runs, if it is one.
    #[must_use]
    pub const fn installer(&self) -> Option<&InstallerOptions> {
        match self {
            Self::Installer(options) => Some(options),
            Self::Files { .. } | Self::Fonts => None,
        }
    }

    /// Whether the files are installed as fonts.
    #[must_use]
    pub const fn is_fonts(&self) -> bool {
        matches!(self, Self::Fonts)
    }

    /// The `bin` entries. Empty unless the files stay in the dependency folder.
    #[must_use]
    pub fn bin(&self) -> &[String] {
        match self {
            Self::Files { bin, .. } => bin,
            Self::Fonts | Self::Installer(_) => &[],
        }
    }

    /// The menu shortcuts. Empty unless the files stay in the dependency folder.
    #[must_use]
    pub fn shortcuts(&self) -> &[crate::shortcuts::Shortcut] {
        match self {
            Self::Files { shortcuts, .. } => shortcuts,
            Self::Fonts | Self::Installer(_) => &[],
        }
    }

    /// The `install` key that writes this placement back to a config.
    #[must_use]
    pub fn install_value(&self) -> Option<serde_json::Value> {
        match self {
            Self::Files { .. } => None,
            Self::Fonts => Some(InstallKey::Word(crate::installer::Word::Font).as_value()),
            Self::Installer(options) => Some(options.as_key()),
        }
    }
}

impl Dependency {
    /// The `vendorFolder` that places this dependency: its own, else the user font folder for
    /// fonts.
    #[must_use]
    pub fn folder_key(&self) -> Option<&str> {
        self.vendor_folder.as_deref().or_else(|| {
            self.placement
                .is_fonts()
                .then_some(crate::fonts::FONT_FOLDER)
        })
    }

    /// The links `bin` writes into the dependency folder on this platform.
    #[must_use]
    pub fn links(&self) -> Vec<crate::bin_links::Link> {
        crate::bin_links::links(self.placement.bin())
    }

    /// The files `bin` links write, relative to the dependency folder.
    #[must_use]
    pub fn link_files(&self) -> Vec<String> {
        self.links().into_iter().map(|link| link.file).collect()
    }

    /// Where a person can look the dependency up: its repository, or its `url`'s site while the
    /// `url` still holds a placeholder.
    #[must_use]
    pub fn link(&self) -> Cow<'_, str> {
        browsable_url(&self.repository)
    }

    /// The dependency's file specs, each with where it downloads from.
    #[must_use]
    pub fn specs(&self) -> Vec<(Fetch<'_>, FileSpec)> {
        flatten_files(&self.files)
            .into_iter()
            .map(|spec| (Fetch::of(&self.source, &spec.input), spec))
            .collect()
    }

    /// Whether this dependency downloads from a `url` rather than GitHub.
    #[must_use]
    pub const fn is_url(&self) -> bool {
        matches!(self.source, Source::Url(_))
    }

    /// The dependency's folders and patterns, in the repository and inside archives, at
    /// `version`.
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::InvalidSelection`] for a selection that cannot be used.
    pub fn selections(&self, version: &str) -> Result<Selections> {
        Selections::of(&self.files, version, !self.is_url())
            .map_err(|invalid| invalid.named(&self.name))
    }

    /// The `hashVersionFile` path to track, resolving `true` to the first declared file.
    ///
    /// `None` means "track releases instead".
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::InvalidHashVersionFile`] or
    /// [`VendorError::InvalidHashVersionFileTarget`] when `true` cannot be resolved to a file.
    pub fn hash_version_target(&self) -> Result<Option<String>> {
        match &self.hash_version_file {
            None | Some(HashVersionFile::Flag(false)) => Ok(None),
            Some(HashVersionFile::Path(path)) if path.is_empty() => Ok(None),
            Some(HashVersionFile::Path(path)) => Ok(Some(path.clone())),
            Some(HashVersionFile::Flag(true)) => match self.files.first() {
                Some(first) if entry_inputs(first).next().is_some_and(is_selection) => {
                    Err(VendorError::HashVersionFileNeedsFile {
                        name: self.name.clone(),
                    })
                }
                Some(FileEntry::Simple(first)) => Ok(Some(first.clone())),
                Some(FileEntry::Mapped(map)) => map
                    .keys()
                    .next()
                    .cloned()
                    .map(Some)
                    .ok_or(VendorError::InvalidHashVersionFile),
                None => Err(VendorError::InvalidHashVersionFileTarget("undefined")),
            },
        }
    }
}

#[cfg(test)]
mod tests;
