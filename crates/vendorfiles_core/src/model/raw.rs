//! A dependency entry as the config writes it, and the `default` block.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use super::files::{FileEntry, entry_inputs, expand_url_files, files_config_value};
use super::latest::Latest;
use super::{Dependency, Placement, Source};
use crate::error::{Result, VendorError};
use crate::installer::{InstallKey, InstallerOptions};
use crate::template::owner_and_name_from_repo_url;

/// `hashVersionFile`: either `true` (use the first declared file) or an explicit path.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum HashVersionFile {
    Flag(bool),
    Path(String),
}

/// Deserialises a field, treating a type mismatch as "absent".
///
/// The input is always a `serde_json::Value` tree (every config format is normalised to one
/// at load time), so round-tripping through `Value` here is exact, not lossy.
fn de_lenient<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(serde_json::from_value(value).ok())
}

/// JavaScript truthiness, which the reference applies to `locked` and `hashVersionFile`.
fn truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => true,
    }
}

/// Reads a flag by its truthiness, so YAML's `locked: yes` locks as it does in the reference.
fn de_truthy<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<bool>, D::Error> {
    Ok(Option::<serde_json::Value>::deserialize(deserializer)?.map(|value| truthy(&value)))
}

/// Reads `hashVersionFile` as the reference does: a non-empty string is a path, and any other
/// value is a flag by its truthiness.
fn de_hash_version_file<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<HashVersionFile>, D::Error> {
    Ok(
        Option::<serde_json::Value>::deserialize(deserializer)?.map(|value| match value {
            serde_json::Value::String(path) if !path.is_empty() => HashVersionFile::Path(path),
            other => HashVersionFile::Flag(truthy(&other)),
        }),
    )
}

/// Like [`de_lenient`], but accepts a bare string or mapping as a single-element array.
fn de_files<'de, D>(deserializer: D) -> std::result::Result<Option<Vec<FileEntry>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(FileEntry),
        Many(Vec<FileEntry>),
    }

    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(match serde_json::from_value::<OneOrMany>(value).ok() {
        None => None,
        Some(OneOrMany::One(single)) => Some(vec![single]),
        Some(OneOrMany::Many(list)) => Some(list),
    })
}

/// Options shared by every dependency via the `default` / `defaultVendorOptions` block.
///
/// The reference merges *whatever keys are present*, so every dependency key is mirrored here.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DefaultOptions {
    #[serde(default, deserialize_with = "de_lenient")]
    pub repository: Option<String>,
    #[serde(default, deserialize_with = "de_lenient")]
    pub url: Option<String>,
    #[serde(default, deserialize_with = "de_lenient")]
    pub latest: Option<Latest>,
    #[serde(default, deserialize_with = "de_files")]
    pub files: Option<Vec<FileEntry>>,
    #[serde(default, deserialize_with = "de_lenient")]
    pub version: Option<String>,
    #[serde(
        rename = "hashVersionFile",
        default,
        deserialize_with = "de_hash_version_file"
    )]
    pub hash_version_file: Option<HashVersionFile>,
    #[serde(rename = "vendorFolder", default, deserialize_with = "de_lenient")]
    pub vendor_folder: Option<String>,
    #[serde(rename = "releaseRegex", default, deserialize_with = "de_lenient")]
    pub release_regex: Option<String>,
    #[serde(default, deserialize_with = "de_truthy")]
    pub locked: Option<bool>,
    #[serde(default, deserialize_with = "de_lenient")]
    pub name: Option<String>,
    #[serde(default)]
    pub install: Option<serde_json::Value>,
}

/// A dependency exactly as written in the config file.
///
/// Every field is optional because the reference tool only validates on `sync`; other code
/// paths tolerate - and sometimes rely on - missing keys.
///
/// Field order is the order a newly written dependency appears in the config file, and is
/// chosen to match the reference project's own examples (`version`, `repository`, `files`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RawDependency {
    #[serde(
        default,
        deserialize_with = "de_lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub version: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub repository: Option<String>,
    /// Where a dependency that is not on GitHub downloads from. Files reference it as `{url}`.
    #[serde(
        default,
        deserialize_with = "de_lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub url: Option<String>,
    /// Where a `url` dependency's latest version comes from.
    #[serde(
        default,
        deserialize_with = "de_lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub latest: Option<Latest>,
    #[serde(
        default,
        deserialize_with = "de_files",
        skip_serializing_if = "Option::is_none"
    )]
    pub files: Option<Vec<FileEntry>>,
    /// Installed files to expose as commands at the top of the dependency folder. One path or a
    /// list; anything else is an error, since a dropped `bin` would leave the commands unlinked.
    #[serde(
        default,
        deserialize_with = "de_one_or_many",
        skip_serializing_if = "Option::is_none"
    )]
    pub bin: Option<Vec<String>>,
    #[serde(
        rename = "hashVersionFile",
        default,
        deserialize_with = "de_hash_version_file",
        skip_serializing_if = "Option::is_none"
    )]
    pub hash_version_file: Option<HashVersionFile>,
    #[serde(
        default,
        deserialize_with = "de_lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(
        rename = "vendorFolder",
        default,
        deserialize_with = "de_lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub vendor_folder: Option<String>,
    #[serde(
        rename = "releaseRegex",
        default,
        deserialize_with = "de_lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub release_regex: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_truthy",
        skip_serializing_if = "Option::is_none"
    )]
    pub locked: Option<bool>,
    /// Where the downloaded files go instead of the vendor folder. `installer` runs the download
    /// as an installer. Kept as written and checked by [`RawDependency::installer`], so a mistyped
    /// key fails rather than vanishing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<serde_json::Value>,
    /// Other names a command accepts for this dependency.
    #[serde(
        default,
        deserialize_with = "de_lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub alias: Option<Aliases>,
    /// Menu shortcuts to the dependency's programs. Kept as written and checked by
    /// [`RawDependency::shortcuts`], so a mistyped value fails rather than vanishing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<serde_json::Value>,
}

/// One string or a list of them, as a list.
fn de_one_or_many<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    Ok(Option::<Aliases>::deserialize(deserializer)?.map(|many| many.0))
}

/// A dependency's other names, written as one string or a list of them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Aliases(pub Vec<String>);

impl Serialize for Aliases {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => one.serialize(serializer),
            many => many.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Aliases {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum OneOrMany {
            One(String),
            Many(Vec<String>),
        }

        Ok(match OneOrMany::deserialize(deserializer)? {
            OneOrMany::One(one) => Self(vec![one]),
            OneOrMany::Many(many) => Self(many),
        })
    }
}

impl RawDependency {
    /// The installer the `install` key runs, or `None` when it runs none.
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::InvalidInstallerKey`] when the key holds anything else.
    pub fn installer(&self, name: &str) -> Result<Option<InstallerOptions>> {
        Ok(self.install_key(name)?.and_then(|key| key.options()))
    }

    /// The `install` key, parsed.
    fn install_key(&self, name: &str) -> Result<Option<InstallKey>> {
        self.install
            .as_ref()
            .map(|value| {
                serde_json::from_value::<InstallKey>(value.clone()).map_err(|_| {
                    VendorError::InvalidInstallerKey {
                        name: name.to_owned(),
                    }
                })
            })
            .transpose()
    }

    /// Where the dependency's files go, checking that `bin` and `shortcut` suit it.
    ///
    /// # Errors
    ///
    /// [`VendorError::InvalidInstallerKey`] for an `install` key of the wrong shape,
    /// [`VendorError::InvalidBin`] for `bin` on fonts or an installer,
    /// [`VendorError::InvalidShortcutKey`] for a `shortcut` of the wrong shape, and
    /// [`VendorError::ShortcutWithInstaller`] or [`VendorError::ShortcutWithFonts`] for a
    /// shortcut on either.
    pub fn placement(&self, name: &str) -> Result<Placement> {
        let key = self.install_key(name)?;
        let fonts = key.as_ref().is_some_and(InstallKey::is_font);
        let installer = key.and_then(|key| key.options());
        let bin = self.bin.clone().unwrap_or_default();
        if let Some(entry) = bin.first() {
            let reason = if fonts {
                Some("has nothing to link, because fonts are not commands")
            } else if installer.is_some() {
                Some("has nothing to link, because an installer keeps no files")
            } else {
                None
            };
            if let Some(reason) = reason {
                return Err(VendorError::InvalidBin {
                    name: name.to_owned(),
                    entry: entry.clone(),
                    reason: reason.to_owned(),
                });
            }
        }
        let shortcuts = self.shortcuts(name)?;
        let name = name.to_owned();
        match installer {
            Some(_) if !shortcuts.is_empty() => Err(VendorError::ShortcutWithInstaller { name }),
            Some(options) => Ok(Placement::Installer(options)),
            None if fonts && !shortcuts.is_empty() => Err(VendorError::ShortcutWithFonts { name }),
            None if fonts => Ok(Placement::Fonts),
            None => Ok(Placement::Files { bin, shortcuts }),
        }
    }

    /// The menu shortcuts `shortcut` asks for.
    ///
    /// # Errors
    ///
    /// [`VendorError::InvalidShortcutKey`] for a value of another shape.
    pub fn shortcuts(&self, name: &str) -> Result<Vec<crate::shortcuts::Shortcut>> {
        self.shortcut.as_ref().map_or_else(
            || Ok(Vec::new()),
            |value| crate::shortcuts::parse(name, value, self.bin.as_deref().unwrap_or_default()),
        )
    }

    /// Whether `install: font` installs the files as fonts.
    #[must_use]
    pub fn installs_fonts(&self) -> bool {
        self.install
            .as_ref()
            .and_then(|value| serde_json::from_value::<InstallKey>(value.clone()).ok())
            .is_some_and(|key| key.is_font())
    }

    /// The `vendorFolder` that places this dependency: its own, else the user font folder for
    /// fonts.
    #[must_use]
    pub fn folder_key(&self) -> Option<&str> {
        self.vendor_folder
            .as_deref()
            .or_else(|| self.installs_fonts().then_some(crate::fonts::FONT_FOLDER))
    }

    /// Fills unset fields from the config's `default` block, matching the reference's `??=`.
    ///
    /// Keys that belong to one kind of dependency fill only that kind, so a default
    /// `repository` never turns a `url` dependency into an invalid mix of both.
    pub fn apply_defaults(&mut self, defaults: &DefaultOptions) {
        macro_rules! fill {
            ($($field:ident),+ $(,)?) => {$(
                if self.$field.is_none() {
                    self.$field.clone_from(&defaults.$field);
                }
            )+};
        }
        if self.repository.is_none() {
            fill!(url);
        }
        if self.url.is_none() {
            fill!(repository, hash_version_file, release_regex);
        }
        if self.repository.is_none()
            && let Some(default) = &defaults.latest
        {
            self.latest
                .get_or_insert_with(Latest::default)
                .fill_from(default);
        }
        fill!(install);
        // Fonts go to the user font folder unless the dependency itself names another.
        if !self.installs_fonts() {
            fill!(vendor_folder);
        }
        fill!(files, version, locked, name);
        self.files = self.files.take().map(|files| self.url_files(files));
    }

    /// The entry as a config file writes it, with `files` in the short form where it fits.
    ///
    /// # Errors
    ///
    /// Returns the serializer's error when the entry cannot be represented as JSON.
    pub fn config_value(&self) -> serde_json::Result<serde_json::Value> {
        let mut value = serde_json::to_value(self)?;
        if let (Some(files), Some(slot)) = (&self.files, value.get_mut("files")) {
            *slot = files_config_value(files, self.url.as_deref());
        }
        if self.installs_fonts()
            && let Some(items) = value.get("files").and_then(serde_json::Value::as_array)
            && let [archive] = items.as_slice()
        {
            value["files"] = archive.clone();
        }
        Ok(value)
    }

    /// `files` in the full form, expanding a `url` dependency's short form.
    fn url_files(&self, files: Vec<FileEntry>) -> Vec<FileEntry> {
        self.url
            .as_deref()
            .and_then(|url| expand_url_files(&files, url))
            .unwrap_or(files)
    }

    /// Clears every field whose value the `default` block already supplies.
    ///
    /// Used before writing a newly installed dependency back to the config, so the entry
    /// carries only what is actually specific to it rather than restating the defaults.
    pub fn strip_defaults(&mut self, defaults: &DefaultOptions) {
        macro_rules! clear_if_default {
            ($($field:ident),+ $(,)?) => {$(
                if self.$field.is_some() && self.$field == defaults.$field {
                    self.$field = None;
                }
            )+};
        }
        if let (Some(latest), Some(default)) = (&mut self.latest, &defaults.latest) {
            latest.strip(default);
            if *latest == Latest::default() {
                self.latest = None;
            }
        }
        clear_if_default!(
            repository,
            url,
            files,
            version,
            hash_version_file,
            release_regex,
            locked,
            name,
            install,
        );
        // `install: false` matters only to override a default.
        if defaults.install.is_none() && self.install == Some(serde_json::Value::Bool(false)) {
            self.install = None;
        }
        if !self.installs_fonts() {
            clear_if_default!(vendor_folder);
        }
    }

    /// Whether this is a `url` dependency rather than a GitHub one.
    #[must_use]
    pub const fn is_url(&self) -> bool {
        self.url.is_some()
    }

    /// Turns a config entry into an installable [`Dependency`].
    ///
    /// `fallback_name` is the config key; the reference prefers it over the repository name
    /// and only consults `name` when the entry did not come from the dependency map. A `url`
    /// dependency with neither is named after the url's host.
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::InvalidGitHubUrl`] when `repository` is missing or unparseable.
    pub fn resolve(&self, fallback_name: &str) -> Result<Dependency> {
        self.resolve_with(fallback_name, |name| self.placement(name))
    }

    /// Validates an entry and resolves it with the same placement used for validation.
    ///
    /// # Errors
    /// Returns the first validation or source resolution error.
    pub fn validate_and_resolve(&self, name: &str) -> Result<Dependency> {
        let placement = self.validated_placement(name)?;
        self.resolve_with(name, |_| Ok(placement))
    }

    fn resolve_with(
        &self,
        fallback_name: &str,
        placement: impl FnOnce(&str) -> Result<Placement>,
    ) -> Result<Dependency> {
        let (source, repository, own_name) = if let Some(url) = &self.url {
            let host = reqwest::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .unwrap_or_else(|| url.clone());
            let mut source = self.latest.clone().unwrap_or_default().source(url.clone());
            let inputs = self
                .url_files(self.files.clone().unwrap_or_default())
                .iter()
                .flat_map(|entry| entry_inputs(entry).map(str::to_owned).collect::<Vec<_>>())
                .collect::<Vec<_>>();
            source.wanted = Some(source.wanted_values(&inputs));
            (Source::Url(Box::new(source)), url.clone(), host)
        } else {
            let repository = self
                .repository
                .clone()
                .ok_or_else(|| VendorError::InvalidGitHubUrl("undefined".to_owned()))?;
            let repo = owner_and_name_from_repo_url(&repository)?;
            let own_name = repo.name.clone();
            (Source::GitHub(repo), repository, own_name)
        };
        let name = if fallback_name.is_empty() {
            self.name
                .clone()
                .filter(|n| !n.is_empty())
                .unwrap_or(own_name)
        } else {
            fallback_name.to_owned()
        };

        let placement = placement(&name)?;
        Ok(Dependency {
            name,
            source,
            repository,
            files: self.url_files(self.files.clone().unwrap_or_default()),
            version: self.version.clone().filter(|v| !v.is_empty()),
            hash_version_file: self.hash_version_file.clone(),
            vendor_folder: self.vendor_folder.clone(),
            release_regex: self.release_regex.clone().filter(|r| !r.is_empty()),
            locked: self.locked.unwrap_or(false),
            placement,
            shortcut: self.shortcut.clone(),
            aliases: self.alias.clone().unwrap_or_default().0,
        })
    }
}
