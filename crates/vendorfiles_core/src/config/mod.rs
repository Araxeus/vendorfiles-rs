//! Config discovery, the [`Workspace`] that owns everything parsed out of it, and write-back.

mod aliases;
pub mod document;
pub mod format;
pub mod starter;
pub mod yaml_emit;

use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::error::{Result, VendorError};
use crate::fsx::{anchor, expand_home, join_normalized, normalize, real_path};
use crate::model::{DefaultOptions, Latest, RawDependency, VendorConfig};
use crate::template::replace_vendor_folder;

pub use document::ConfigDocument;
pub use format::{ConfigFormat, Indent};

/// The file names searched for, in priority order.
pub const CONFIG_FILE_NAMES: [&str; 6] = [
    "vendor.toml",
    "vendor.yml",
    "vendor.yaml",
    "vendor.json",
    "vendor.json5",
    PACKAGE_JSON,
];

/// The one config file name another tool owns. It counts as a config only when it holds one of
/// [`PACKAGE_JSON_KEYS`], or when `-c` names it.
pub const PACKAGE_JSON: &str = "package.json";

/// The top-level keys that make a `package.json` a vendor config.
const PACKAGE_JSON_KEYS: [&str; 3] = ["vendorConfig", "vendorDependencies", "defaultVendorOptions"];

/// Where the config lives, what it is written in, and how its text ends.
#[derive(Debug, Clone)]
pub struct ConfigFileSettings {
    pub format: ConfigFormat,
    pub path: PathBuf,
    pub final_newline: String,
    /// The user's own config: the one `-c` names, or `VENDOR_CONFIG` or `DEFAULT_VENDOR_CONFIG`
    /// points at. Only this one is trusted without `--trust`, so a cloned project is not.
    pub personal: bool,
}

/// The config file: how to write it, and its editable contents.
#[derive(Debug, Clone)]
pub struct ConfigFile {
    pub settings: ConfigFileSettings,
    pub document: ConfigDocument,
}

impl ConfigFile {
    /// Renders and writes the document atomically, restoring the original trailing newline.
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::WriteFile`] if the file cannot be written.
    pub async fn write(&self) -> Result<()> {
        let mut body = self.document.render();
        // `toml_edit` writes LF throughout, so a CRLF file gets its line endings back here.
        if self.settings.format == ConfigFormat::Toml && self.settings.final_newline == "\r\n" {
            body = body.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        let data = format!("{body}{}", self.settings.final_newline);
        crate::fsx::write_atomic(&self.settings.path, &data)
            .await
            .map_err(|source| VendorError::WriteFile {
                path: self.settings.path.clone(),
                source,
            })
    }

    /// The config file path as the reference prints it.
    #[must_use]
    pub fn display_path(&self) -> String {
        self.settings.path.display().to_string()
    }
}

/// The loaded project: config block, dependencies with defaults applied, and the raw file.
///
/// `Workspace` is the sole owner of config state for the lifetime of a command. Operations
/// borrow it mutably and clone the single dependency they act on, which keeps every signature
/// free of lifetime parameters at a cost that is invisible next to a network round-trip.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub config: VendorConfig,
    pub dependencies: IndexMap<String, RawDependency>,
    pub defaults: DefaultOptions,
    pub file: ConfigFile,
}

impl Workspace {
    /// The line a command prints when the config declares no dependencies.
    #[must_use]
    pub fn no_dependencies_notice(&self) -> String {
        format!("no dependencies in {}", self.file.display_path())
    }

    /// Loads the config file, searching `config_location` (or the environment) for it.
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::NoConfigFile`] when no config file is found, [`VendorError::ReadFile`]
    /// when the start path (or a set `DEFAULT_VENDOR_CONFIG`) does not exist,
    /// [`VendorError::ParseConfig`] when the file is malformed, or one of the `Invalid*Key`
    /// variants when a modelled key has the wrong type.
    pub async fn load(config_location: Option<&str>) -> Result<Self> {
        let (path, text, personal) = discover(config_location).await?;

        Self::from_text(path, &text, personal)
    }

    pub(crate) async fn reload(&mut self) -> Result<()> {
        let path = self.file.settings.path.clone();
        let text =
            tokio::fs::read_to_string(&path)
                .await
                .map_err(|source| VendorError::ReadFile {
                    path: path.clone(),
                    source,
                })?;
        *self = Self::from_text(path, &text, self.file.settings.personal)?;
        Ok(())
    }

    fn from_text(path: PathBuf, text: &str, personal: bool) -> Result<Self> {
        let format = ConfigFormat::from_path(&path);
        let canonical = format.parse(text, &path)?;
        let document = ConfigDocument::parse(format, text, &path)?;
        let display_path = path.display().to_string();

        let config = read_vendor_config(&canonical, &display_path)?;
        check_url_keys(&canonical)?;
        let defaults = read_defaults(&canonical);
        let mut dependencies = read_dependencies(&canonical, &display_path)?;
        aliases::check(&canonical, &dependencies)?;
        for dependency in dependencies.values_mut() {
            dependency.apply_defaults(&defaults);
        }

        Ok(Self {
            config,
            dependencies,
            defaults,
            file: ConfigFile {
                settings: ConfigFileSettings {
                    format,
                    path,
                    final_newline: format::final_newline(text),
                    personal,
                },
                document,
            },
        })
    }

    /// The config file the search resolves to, without parsing it.
    ///
    /// `vendor config` and `vendor config edit` answer with a path whether or not the file
    /// parses - a config that no longer loads is exactly when the path is worth asking for.
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::NoConfigFile`] when no config file is found, or
    /// [`VendorError::ReadFile`] when the start path (or a set `DEFAULT_VENDOR_CONFIG`) does not
    /// exist.
    pub async fn locate(config_location: Option<&str>) -> Result<PathBuf> {
        discover(config_location).await.map(|(path, _, _)| path)
    }

    /// Holds this config for one mutating command, waiting while another process holds it.
    ///
    /// The lock file lives in the temporary folder, named after the config's path, so no project
    /// gains a file. It is released when the returned file is dropped.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of a lock file that cannot be opened or locked.
    pub async fn lock(&self) -> Result<std::fs::File> {
        lock_path(&lock_identity(&self.file.settings.path), "vendorfiles").await
    }

    pub(crate) async fn lock_folders(
        &self,
        folders: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Vec<std::fs::File>> {
        let mut paths = std::collections::BTreeSet::new();
        for folder in folders {
            for path in [
                self.lockfile_path(&folder),
                folder.join(crate::lockfile::LOCKFILE_NAME),
            ] {
                paths.insert(lock_identity(&path));
            }
        }
        let mut guards = Vec::new();
        for path in paths {
            guards.push(lock_path(&path, "vendorfiles-output").await?);
        }
        Ok(guards)
    }

    /// The folder a dependency's files are written to.
    #[must_use]
    pub fn dependency_folder(&self, vendor_folder: Option<&str>, name: &str) -> PathBuf {
        dependency_folder(&self.config, &self.file.settings.path, vendor_folder, name)
    }

    /// The lockfile covering a dependency: the shared one with `singleLockfile`, else the
    /// dependency folder's own.
    #[must_use]
    pub fn lockfile_path(&self, dependency_folder: &Path) -> PathBuf {
        let dir = self.config.single_lockfile.as_deref().map_or_else(
            || dependency_folder.to_path_buf(),
            |dir| {
                let base = self
                    .file
                    .settings
                    .path
                    .parent()
                    .unwrap_or_else(|| Path::new("."));
                anchor(
                    base,
                    &replace_vendor_folder(dir, &self.config.vendor_folder),
                )
            },
        );
        dir.join(crate::lockfile::LOCKFILE_NAME)
    }
}

// Resolve aliases even before the destination directory exists.
fn lock_identity(path: &Path) -> PathBuf {
    let resolved = path
        .ancestors()
        .find_map(|parent| {
            let root = real_path(parent).ok()?;
            let tail = path.strip_prefix(parent).ok()?;
            Some(if tail.as_os_str().is_empty() {
                root
            } else {
                root.join(tail)
            })
        })
        .unwrap_or_else(|| path.to_owned());
    #[cfg(windows)]
    let resolved = PathBuf::from(resolved.to_string_lossy().to_lowercase());
    resolved
}

async fn lock_path(resource: &Path, prefix: &str) -> Result<std::fs::File> {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(resource.as_os_str().as_encoded_bytes());
    let mut id = [0_u8; 8];
    id.copy_from_slice(&digest[..8]);
    let id = u64::from_be_bytes(id);
    let path = std::env::temp_dir().join(format!("{prefix}-{id:016x}.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => return Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    crate::ui::warning(format!(
        "Waiting for another vendor command on {}",
        resource.display()
    ));
    crate::blocking(move || file.lock().map(|()| file))
        .await?
        .map_err(Into::into)
}

/// Runs the config search, returning the file that wins it, the text it holds, and whether it is
/// the user's own config (see [`ConfigFileSettings::personal`]).
///
/// The one place the search order lives: the start path, then the search itself, then
/// `DEFAULT_VENDOR_CONFIG` as a last resort.
async fn discover(config_location: Option<&str>) -> Result<(PathBuf, String, bool)> {
    let explicit = config_location.is_some_and(|location| !location.is_empty());
    // Without `-c`, a set `VENDOR_CONFIG` is where the search starts, so what it finds is the
    // config the user pointed at.
    let chosen =
        explicit || std::env::var_os("VENDOR_CONFIG").is_some_and(|value| !value.is_empty());
    let start = resolve_start_path(config_location);
    let folder = real_path(&start)?;
    let (path, text) = match find_config_file(&folder).await {
        Some(found) => found,
        // An explicit `-c` names one config; silently using another would defeat it.
        None if explicit => return Err(VendorError::NoConfigFile),
        None => {
            let (path, text) = default_config_file()
                .await?
                .ok_or(VendorError::NoConfigFile)?;
            return Ok((path, text, true));
        }
    };
    // Running from the home folder finds the global config by searching, and it is still yours.
    let personal = chosen
        || matches!(
            default_config_file().await,
            Ok(Some((default, _))) if same_file(&default, &path)
        );
    Ok((path, text, personal))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Resolves the folder (or file) the config search starts from.
///
/// `-c` beats `VENDOR_CONFIG` beats `INIT_CWD` beats `PWD` beats the process cwd - and, as in
/// the reference, an empty value falls through to the next candidate.
///
/// This picks where the search *starts*; `DEFAULT_VENDOR_CONFIG` is a separate, later step -
/// see [`default_config_file`] - reached only once the search here has found nothing.
fn resolve_start_path(config_location: Option<&str>) -> PathBuf {
    let from_env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
    config_location
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| from_env("VENDOR_CONFIG"))
        .or_else(|| from_env("INIT_CWD"))
        .or_else(|| from_env("PWD"))
        .map_or_else(
            || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            |start| PathBuf::from(expand_home(&start)),
        )
}

/// Searches `DEFAULT_VENDOR_CONFIG` - the last resort once the usual search has come up empty.
///
/// Unset or empty means there is no fallback. A value that names nothing is a mistake worth
/// hearing about, so it fails with [`VendorError::ReadFile`] rather than falling through.
async fn default_config_file() -> Result<Option<(PathBuf, String)>> {
    let Some(location) = std::env::var("DEFAULT_VENDOR_CONFIG")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let folder = real_path(Path::new(&expand_home(&location)))?;
    Ok(find_config_file(&folder).await)
}

/// Finds the first config file at `folder_or_file`, returning its path and contents.
async fn find_config_file(folder_or_file: &Path) -> Option<(PathBuf, String)> {
    let as_str = folder_or_file.to_string_lossy();
    if CONFIG_FILE_NAMES.iter().any(|name| as_str.ends_with(name))
        && let Ok(text) = tokio::fs::read_to_string(folder_or_file).await
    {
        return Some((folder_or_file.to_path_buf(), text));
    }
    for name in CONFIG_FILE_NAMES {
        let candidate = folder_or_file.join(name);
        if let Ok(text) = tokio::fs::read_to_string(&candidate).await
            && (name != PACKAGE_JSON || has_vendor_keys(&text))
        {
            return Some((normalize(&candidate), text));
        }
    }
    None
}

/// Whether a `package.json` holds vendor keys.
///
/// A file that does not parse counts, so its parse error reaches the user.
fn has_vendor_keys(text: &str) -> bool {
    ConfigFormat::Json
        .parse(text, Path::new(PACKAGE_JSON))
        .map_or(true, |value| {
            PACKAGE_JSON_KEYS.iter().any(|key| value.get(key).is_some())
        })
}

/// The folder or file the config search starts from, made absolute.
///
/// `vendor init` creates its config here when given nothing else.
#[must_use]
pub fn search_start(config_location: Option<&str>) -> PathBuf {
    let start = resolve_start_path(config_location);
    std::path::absolute(&start).unwrap_or(start)
}

/// The config file the search finds in `folder` itself, without the `DEFAULT_VENDOR_CONFIG`
/// fallback.
pub async fn config_in(folder: &Path) -> Option<PathBuf> {
    find_config_file(folder).await.map(|(path, _)| path)
}

/// A `package.json` in `folder` that the search passes over because it holds no vendor keys.
///
/// The folder is resolved as the search resolves it, so the path compares equal to a config
/// found beside it, even where `TEMP` is an 8.3 short name.
pub async fn unclaimed_package_json(folder: &Path) -> Option<PathBuf> {
    let path = real_path(folder).ok()?.join(PACKAGE_JSON);
    let text = tokio::fs::read_to_string(&path).await.ok()?;
    (!has_vendor_keys(&text)).then(|| normalize(&path))
}

/// Reads `vendorConfig`, falling back to the default folder when absent or falsy.
fn read_vendor_config(canonical: &serde_json::Value, path: &str) -> Result<VendorConfig> {
    let invalid = || VendorError::InvalidConfigKey(path.to_owned());
    match canonical.get("vendorConfig") {
        None => Ok(VendorConfig::default()),
        Some(value) if is_falsy(value) => Ok(VendorConfig::default()),
        Some(serde_json::Value::Object(map)) => {
            let mut config = VendorConfig::default();
            match map.get("vendorFolder") {
                None => {}
                Some(v) if is_falsy(v) => {}
                Some(serde_json::Value::String(folder)) => config.vendor_folder.clone_from(folder),
                Some(_) => return Err(invalid()),
            }
            match map.get("singleLockfile") {
                None => {}
                Some(v) if is_falsy(v) => {}
                Some(serde_json::Value::Bool(_)) => config.single_lockfile = Some(".".to_owned()),
                Some(serde_json::Value::String(folder)) => {
                    config.single_lockfile = Some(folder.clone());
                }
                Some(_) => return Err(invalid()),
            }
            match map.get("relaunchPrograms") {
                None => {}
                Some(serde_json::Value::Bool(relaunch)) => config.relaunch_programs = *relaunch,
                Some(v) if is_falsy(v) => {}
                Some(_) => return Err(invalid()),
            }
            Ok(config)
        }
        Some(_) => Err(invalid()),
    }
}

/// Reads `vendorDependencies`, tolerating a missing or falsy key.
fn read_dependencies(
    canonical: &serde_json::Value,
    path: &str,
) -> Result<IndexMap<String, RawDependency>> {
    let invalid = || VendorError::InvalidDependenciesKey(path.to_owned());
    match canonical.get("vendorDependencies") {
        None => Ok(IndexMap::new()),
        Some(value) if is_falsy(value) => Ok(IndexMap::new()),
        Some(value @ serde_json::Value::Object(_)) => {
            serde_json::from_value(value.clone()).map_err(|_| invalid())
        }
        Some(_) => Err(invalid()),
    }
}

/// Refuses a `url` that holds anything but a string, and a `latest` that is neither a string nor
/// an object of strings under the keys it takes.
///
/// The rest of the config is read leniently, as the reference reads it, so a wrong type counts as
/// absent. Dropping one of these keys would silently turn a tracked dependency into one that
/// installs once, and YAML makes that easy because it reads an unquoted `{url}` as a map.
fn check_url_keys(canonical: &serde_json::Value) -> Result<()> {
    let dependencies = canonical
        .get("vendorDependencies")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, block)| (format!("vendorDependencies.{name}"), block));
    let defaults = ["defaultVendorOptions", "default"]
        .into_iter()
        .filter_map(|key| canonical.get(key).map(|block| (key.to_owned(), block)));
    for (prefix, block) in dependencies.chain(defaults) {
        let Some(map) = block.as_object() else {
            continue;
        };
        let not_string = |value: &serde_json::Value| !value.is_null() && !value.is_string();
        // Each names the dependency's own files, so no default fits more than one.
        if !prefix.starts_with("vendorDependencies")
            && let Some(key) = ["shortcut", "bin"]
                .into_iter()
                .find(|key| map.get(*key).is_some_and(|value| !value.is_null()))
        {
            return Err(VendorError::KeyInDefaults {
                key: format!("{prefix}.{key}"),
            });
        }
        let paths = |value: &serde_json::Value| match value {
            serde_json::Value::String(_) => true,
            serde_json::Value::Array(items) => items.iter().all(serde_json::Value::is_string),
            _ => false,
        };
        if map
            .get("bin")
            .is_some_and(|bin| !bin.is_null() && !paths(bin))
        {
            return Err(VendorError::InvalidBinKey {
                key: format!("{prefix}.bin"),
            });
        }
        if map.get("url").is_some_and(not_string) {
            return Err(VendorError::KeyNotString {
                key: format!("{prefix}.url"),
            });
        }
        match map.get("latest") {
            None | Some(serde_json::Value::Null | serde_json::Value::String(_)) => {}
            Some(serde_json::Value::Object(latest)) => {
                for (key, value) in latest {
                    if !Latest::KEYS.contains(&key.as_str()) {
                        return Err(VendorError::UnknownLatestKey {
                            key: format!("{prefix}.latest.{key}"),
                        });
                    }
                    if key == "find" {
                        check_find(&format!("{prefix}.latest.find"), value)?;
                        continue;
                    }
                    // YAML reads an unquoted `latest: {url}` as a map whose `url` is null.
                    if !value.is_string() {
                        return Err(VendorError::KeyNotString {
                            key: format!("{prefix}.latest.{key}"),
                        });
                    }
                }
                if latest.is_empty() {
                    return Err(VendorError::InvalidLatestKey {
                        key: format!("{prefix}.latest"),
                    });
                }
            }
            Some(_) => {
                return Err(VendorError::InvalidLatestKey {
                    key: format!("{prefix}.latest"),
                });
            }
        }
    }
    Ok(())
}

/// Refuses a `latest.find` that is not a map of lookups, each a map of strings under the keys a
/// lookup takes.
fn check_find(prefix: &str, find: &serde_json::Value) -> Result<()> {
    let invalid = |key: String| VendorError::InvalidLookupKey { key };
    let lookups = find.as_object().ok_or_else(|| invalid(prefix.to_owned()))?;
    for (name, lookup) in lookups {
        let at = format!("{prefix}.{name}");
        let fields = lookup.as_object().ok_or_else(|| invalid(at.clone()))?;
        for (key, value) in fields {
            if !Latest::LOOKUP_KEYS.contains(&key.as_str()) {
                return Err(invalid(format!("{at}.{key}")));
            }
            if !value.is_string() {
                return Err(VendorError::KeyNotString {
                    key: format!("{at}.{key}"),
                });
            }
        }
    }
    Ok(())
}

/// Reads `defaultVendorOptions`, then `default`.
fn read_defaults(canonical: &serde_json::Value) -> DefaultOptions {
    ["defaultVendorOptions", "default"]
        .into_iter()
        .find_map(|key| canonical.get(key))
        .filter(|v| v.is_object())
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// JavaScript truthiness for the values a config can hold.
fn is_falsy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Bool(b) => !b,
        serde_json::Value::Number(n) => n.as_f64() == Some(0.0),
        serde_json::Value::String(s) => s.is_empty(),
        _ => false,
    }
}

/// The folder a dependency's files land in.
///
/// A dependency's own `vendorFolder` (with `{vendorFolder}` expanded) is used verbatim;
/// otherwise the global folder gets the dependency name appended.
#[must_use]
pub fn dependency_folder(
    config: &VendorConfig,
    config_path: &Path,
    vendor_folder: Option<&str>,
    name: &str,
) -> PathBuf {
    if vendor_folder == Some(crate::fonts::FONT_FOLDER) {
        return join_normalized(&crate::fonts::user_folder(), &[name]);
    }
    let base = config_path.parent().unwrap_or_else(|| Path::new("."));
    vendor_folder.map_or_else(
        || join_normalized(&anchor(base, &config.vendor_folder), &[name]),
        |folder| anchor(base, &replace_vendor_folder(folder, &config.vendor_folder)),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        dependency_folder, is_falsy, read_defaults, read_dependencies, read_vendor_config,
    };
    use crate::model::VendorConfig;
    use std::path::Path;

    fn value(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap()
    }

    /// `vendorfiles.schema.json`, compiled as the draft it declares.
    fn config_schema() -> jsonschema::Validator {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendorfiles.schema.json");
        let schema = value(&std::fs::read_to_string(path).expect("vendorfiles.schema.json"));
        jsonschema::draft202012::new(&schema).expect("the config schema compiles")
    }

    #[test]
    fn the_config_schema_knows_a_dependency_needs_exactly_one_source() {
        let validator = config_schema();
        let config = |dependency: serde_json::Value| serde_json::json!({ "vendorDependencies": { "tool": dependency } });

        for valid in [
            serde_json::json!({ "url": "https://x.io", "files": [{ "{url}": "a" }] }),
            serde_json::json!({ "repository": "https://github.com/a/b", "files": ["a"] }),
            // The default block may supply the source and the files.
            serde_json::json!({ "version": "v1" }),
            serde_json::json!({ "repository": "https://github.com/a/b", "bin": "x/y", "name": "y" }),
            serde_json::json!({
                "url": "https://x.io/v{tag}",
                "latest": { "url": "https://x.io/changes", "regex": "v(\\d+)", "selector": "#latest" },
                "hashVersionFile": false, "files": [{ "{url}": "a" }],
            }),
        ] {
            assert!(validator.is_valid(&config(valid.clone())), "{valid}");
        }
        for invalid in [
            serde_json::json!({
                "repository": "https://github.com/a/b", "url": "https://x.io", "files": ["a"],
            }),
            serde_json::json!({
                "url": "https://x.io", "hashVersionFile": true, "files": [{ "{url}": "a" }],
            }),
            serde_json::json!({
                "repository": "https://github.com/a/b", "latest": { "selector": "h2" }, "files": ["a"],
            }),
        ] {
            assert!(!validator.is_valid(&config(invalid.clone())), "{invalid}");
        }
    }

    #[test]
    fn the_config_schema_takes_an_alias_on_a_dependency_only() {
        let validator = config_schema();
        let dependency = |alias: serde_json::Value| {
            serde_json::json!({ "vendorDependencies": { "tool": {
                "repository": "https://github.com/a/b", "files": ["a"], "alias": alias,
            } } })
        };

        assert!(validator.is_valid(&dependency(serde_json::json!("t"))));
        assert!(validator.is_valid(&dependency(serde_json::json!(["t", "u"]))));
        for invalid in [
            serde_json::json!(7),
            serde_json::json!(""),
            serde_json::json!([]),
        ] {
            assert!(
                !validator.is_valid(&dependency(invalid.clone())),
                "{invalid}"
            );
        }
        assert!(!validator.is_valid(&serde_json::json!({ "default": { "alias": "t" } })));
    }

    #[test]
    fn a_url_key_that_is_not_a_string_is_refused_by_name() {
        let message = |json: &str| {
            super::check_url_keys(&value(json))
                .map_err(|e| e.to_string())
                .err()
        };
        assert_eq!(
            message(r#"{"vendorDependencies":{"a":{"url":{"x":1}}}}"#).as_deref(),
            Some(
                "config key 'vendorDependencies.a.url' must be a string. In YAML, quote a value that starts with '{'"
            )
        );
        assert_eq!(
            message(
                r#"{"vendorDependencies":{"a":{"url":"https://x.io","latest":{"url":{"x":1}}}}}"#
            )
            .as_deref(),
            Some(
                "config key 'vendorDependencies.a.latest.url' must be a string. In YAML, quote a value that starts with '{'"
            )
        );
        assert_eq!(
            message(r#"{"default":{"latest":["v1"]}}"#).as_deref(),
            Some(
                "config key 'default.latest' must be a URL or { url, regex, selector, json, find }"
            )
        );
        assert_eq!(
            message(r#"{"default":{"latest":{"versionRegex":"v1"}}}"#).as_deref(),
            Some(
                "config key 'default.latest.versionRegex' is unknown. 'latest' takes { url, regex, selector, json, find }"
            )
        );
        // YAML's unquoted `latest: {url}` is a map holding a null.
        assert_eq!(
            message(r#"{"vendorDependencies":{"a":{"url":"https://x.io","latest":{"url":null}}}}"#)
                .as_deref(),
            Some(
                "config key 'vendorDependencies.a.latest.url' must be a string. In YAML, quote a value that starts with '{'"
            )
        );
        assert_eq!(
            message(r#"{"vendorDependencies":{"a":{"url":"https://x.io","latest":{}}}}"#)
                .as_deref(),
            Some(
                "config key 'vendorDependencies.a.latest' must be a URL or { url, regex, selector, json, find }"
            )
        );
        assert_eq!(
            message(r#"{"default":{"latest":{"find":{"f":{"jsonPointer":"/x"}}}}}"#).as_deref(),
            Some(
                "config key 'default.latest.find.f.jsonPointer' must be a map of lookups, each { url, regex, selector, json }"
            )
        );
        assert_eq!(
            message(r#"{"default":{"latest":{"find":{"f":{"json":null}}}}}"#).as_deref(),
            Some(
                "config key 'default.latest.find.f.json' must be a string. In YAML, quote a value that starts with '{'"
            )
        );
        assert_eq!(
            message(r#"{"vendorDependencies":{"a":{"bin":true}}}"#).as_deref(),
            Some("config key 'vendorDependencies.a.bin' must be a path or a list of paths")
        );
        assert_eq!(
            message(r#"{"default":{"shortcut":true}}"#).as_deref(),
            Some(
                "config key 'default.shortcut' is not allowed in the default block. Set it on each dependency"
            )
        );
        for fine in [
            r#"{"vendorDependencies":{"a":{"url":"https://x.io","latest":null,"locked":1}}}"#,
            r#"{"vendorDependencies":{"a":{"url":"https://x.io","latest":"https://x.io/v"}}}"#,
            r#"{"vendorDependencies":{"a":{"url":"https://x.io","latest":{"url":"https://x.io/v","json":"/v"}}}}"#,
        ] {
            assert_eq!(message(fine), None, "{fine}");
        }
    }

    #[tokio::test]
    async fn a_crlf_toml_config_keeps_crlf_when_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vendor.toml");
        std::fs::write(&path, "[vendorDependencies.a]\r\nversion = \"v1\"\r\n").unwrap();
        let mut workspace = super::Workspace::load(dir.path().to_str()).await.unwrap();

        workspace
            .file
            .document
            .set_dependency_version("a", "v2")
            .unwrap();
        workspace.file.write().await.unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "[vendorDependencies.a]\r\nversion = \"v2\"\r\n");
    }

    #[test]
    fn vendor_config_defaults_when_absent_or_falsy() {
        assert_eq!(
            read_vendor_config(&value("{}"), "p").unwrap().vendor_folder,
            "./vendor"
        );
        assert_eq!(
            read_vendor_config(&value(r#"{"vendorConfig": null}"#), "p")
                .unwrap()
                .vendor_folder,
            "./vendor"
        );
        assert_eq!(
            read_vendor_config(&value(r#"{"vendorConfig": {}}"#), "p")
                .unwrap()
                .vendor_folder,
            "./vendor"
        );
        assert_eq!(
            read_vendor_config(&value(r#"{"vendorConfig": {"vendorFolder": "x"}}"#), "p")
                .unwrap()
                .vendor_folder,
            "x"
        );
    }

    #[test]
    fn relaunch_programs_is_off_unless_set() {
        let read = |json: &str| {
            read_vendor_config(&value(json), "p")
                .unwrap()
                .relaunch_programs
        };
        assert!(!read(r#"{"vendorConfig": {}}"#));
        assert!(read(r#"{"vendorConfig": {"relaunchPrograms": true}}"#));
        assert!(
            read_vendor_config(
                &value(r#"{"vendorConfig": {"relaunchPrograms": "yes"}}"#),
                "p"
            )
            .is_err()
        );
    }

    #[test]
    fn single_lockfile_accepts_true_or_a_path() {
        let read = |json: &str| {
            read_vendor_config(&value(json), "p")
                .unwrap()
                .single_lockfile
        };
        assert_eq!(read(r#"{"vendorConfig": {}}"#), None);
        assert_eq!(read(r#"{"vendorConfig": {"singleLockfile": false}}"#), None);
        assert_eq!(
            read(r#"{"vendorConfig": {"singleLockfile": true}}"#).as_deref(),
            Some(".")
        );
        assert_eq!(
            read(r#"{"vendorConfig": {"singleLockfile": "locks"}}"#).as_deref(),
            Some("locks")
        );
        assert!(
            read_vendor_config(&value(r#"{"vendorConfig": {"singleLockfile": 5}}"#), "p").is_err()
        );
    }

    #[tokio::test]
    async fn single_lockfile_expands_vendor_folder_and_anchors_to_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("vendor.json");
        let write = |body: &str| std::fs::write(&config, body).unwrap();
        // Compared against the loaded config's own folder: discovery canonicalizes the path, so
        // the temp dir's spelling (e.g. Windows 8.3 short names) can differ from `dir.path()`.
        let lock = |ws: &super::Workspace| {
            let base = ws.file.settings.path.parent().unwrap().to_path_buf();
            (ws.lockfile_path(Path::new("ignored")), base)
        };

        write(
            r#"{"vendorConfig": {"vendorFolder": "libs", "singleLockfile": "{vendorFolder}/locks"}}"#,
        );
        let ws = super::Workspace::load(config.to_str()).await.unwrap();
        let (path, base) = lock(&ws);
        assert_eq!(
            path,
            base.join("libs").join("locks").join("vendor-lock.json")
        );

        write(r#"{"vendorConfig": {"singleLockfile": true}}"#);
        let ws = super::Workspace::load(config.to_str()).await.unwrap();
        let (path, base) = lock(&ws);
        assert_eq!(path, base.join("vendor-lock.json"));
    }

    #[test]
    fn vendor_config_of_the_wrong_type_is_reported_with_the_reference_message() {
        assert_eq!(
            read_vendor_config(&value(r#"{"vendorConfig": "nope"}"#), "vendor.json")
                .unwrap_err()
                .to_string(),
            "Invalid vendorConfig key in vendor.json"
        );
        assert_eq!(
            read_dependencies(&value(r#"{"vendorDependencies": 7}"#), "vendor.json")
                .unwrap_err()
                .to_string(),
            "Invalid vendorDependencies key in vendor.json"
        );
    }

    #[test]
    fn defaults_prefer_the_explicit_key() {
        let d = read_defaults(&value(
            r#"{"default": {"version": "a"}, "defaultVendorOptions": {"version": "b"}}"#,
        ));
        assert_eq!(d.version.as_deref(), Some("b"));
        let d = read_defaults(&value(r#"{"default": {"version": "a"}}"#));
        assert_eq!(d.version.as_deref(), Some("a"));
    }

    #[test]
    fn falsiness_follows_javascript() {
        assert!(is_falsy(&value("null")));
        assert!(is_falsy(&value("false")));
        assert!(is_falsy(&value("0")));
        assert!(is_falsy(&value(r#""""#)));
        assert!(!is_falsy(&value("{}")));
        assert!(!is_falsy(&value("[]")));
    }

    #[test]
    fn dependency_folder_appends_the_name_only_without_an_override() {
        let config = VendorConfig {
            vendor_folder: "./vendor".to_owned(),
            single_lockfile: None,
            relaunch_programs: false,
        };
        let config_path = Path::new("/proj/vendor.json");
        assert_eq!(
            dependency_folder(&config, config_path, None, "fzf"),
            Path::new("/proj").join("vendor").join("fzf")
        );
        assert_eq!(
            dependency_folder(&config, config_path, Some("{vendorFolder}"), "fzf"),
            Path::new("/proj").join("vendor")
        );
        assert_eq!(
            dependency_folder(&config, config_path, Some("{vendorFolder}/sub"), "fzf"),
            Path::new("/proj").join("vendor").join("sub")
        );
    }

    #[test]
    fn a_rooted_vendor_folder_is_used_as_given() {
        // Joining this onto the config's directory would give /root/root/.local/bin.
        let config = VendorConfig {
            vendor_folder: "/root/.local/bin".to_owned(),
            single_lockfile: None,
            relaunch_programs: false,
        };
        let config_path = Path::new("/root/vendor.yml");
        let expected = Path::new("/root").join(".local").join("bin");

        // Inherited through `default.vendorFolder: '{vendorFolder}'`...
        assert_eq!(
            dependency_folder(
                &config,
                config_path,
                Some("{vendorFolder}"),
                "ls-interactive"
            ),
            expected
        );
        // ...set directly on the dependency...
        assert_eq!(
            dependency_folder(
                &config,
                config_path,
                Some("/root/.local/bin"),
                "ls-interactive"
            ),
            expected
        );
        // ...and from the global folder, which still gets the dependency name appended.
        assert_eq!(
            dependency_folder(&config, config_path, None, "ls-interactive"),
            expected.join("ls-interactive")
        );
    }

    #[test]
    fn a_rooted_folder_is_still_normalised() {
        let config = VendorConfig {
            vendor_folder: "/opt/./tools/../bin".to_owned(),
            single_lockfile: None,
            relaunch_programs: false,
        };
        assert_eq!(
            dependency_folder(
                &config,
                Path::new("/proj/vendor.yml"),
                Some("{vendorFolder}"),
                "x"
            ),
            Path::new("/opt").join("bin")
        );
    }

    #[test]
    fn a_relative_vendor_folder_still_follows_the_config_file() {
        // The common case must not move: everything relative stays relative to the config.
        let config = VendorConfig {
            vendor_folder: "./vendor".to_owned(),
            single_lockfile: None,
            relaunch_programs: false,
        };
        for folder in ["./vendor", "vendor", "../shared", "sub/dir"] {
            let resolved = dependency_folder(
                &config,
                Path::new("/proj/nested/vendor.yml"),
                Some(folder),
                "x",
            );
            assert!(
                resolved.starts_with("/proj"),
                "{folder} should resolve under the config directory, got {}",
                resolved.display()
            );
        }
    }
}
