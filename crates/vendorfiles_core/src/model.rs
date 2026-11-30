//! The data model shared by the config file, the lockfile and the install pipeline.
//!
//! Config files are user-authored documents that the reference tool validates late and
//! leniently: a key of the wrong type is ignored until the command that needs it complains.
//! That is reproduced here by deserialising every field through [`de_lenient`], which turns a
//! type mismatch into `None` instead of a hard parse failure, and by keeping validation in
//! [`RawDependency::validate`] where the reference puts it.

use std::borrow::Cow;

use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::{Result, VendorError};
use crate::installer::{InstallKey, InstallerOptions};
use crate::lockfile::{config_files_to_lock_files, flat_files};
use crate::selection::{
    Member, Selections, asset_matcher, is_asset_pattern, is_member_selection, is_selection,
};
use crate::template::{
    basename, browsable_url, expand_url, is_github_url, is_http_url, is_release_path,
    owner_and_name_from_repo_url, replace_version, strip_release_prefix, uses_version,
};
use crate::url_source::page::VersionSelector;
use crate::url_source::{Lookup, UrlSource, is_git_url};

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

/// Where a downloaded input lands.
///
/// A plain string renames the file; a list or map means the input is an archive and the
/// entries name paths *inside* it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum FileTarget {
    /// `"LICENSE": "COPYING"` - save the input under a different name.
    Rename(String),
    /// `"archive.zip": ["a", "b"]` - extract these entries, keeping their names.
    ExtractList(Vec<String>),
    /// `"archive.zip": { "a": "b" }` - extract these entries under new names.
    ExtractMap(IndexMap<String, String>),
    /// Lockfile only: each declared member of an archive, mapped to the members it matched and
    /// where each landed. Written for an archive whose members include a folder or pattern.
    Selected(IndexMap<String, Placed>),
}

/// `files` with `fill` applied to every path and name in them.
#[must_use]
pub fn map_file_strings(files: &[FileEntry], fill: &dyn Fn(&str) -> String) -> Vec<FileEntry> {
    let map = |map: &IndexMap<String, String>| -> IndexMap<String, String> {
        map.iter()
            .map(|(from, to)| (fill(from), fill(to)))
            .collect()
    };
    files
        .iter()
        .map(|entry| match entry {
            FileEntry::Simple(path) => FileEntry::Simple(fill(path)),
            FileEntry::Mapped(pairs) => FileEntry::Mapped(
                pairs
                    .iter()
                    .map(|(input, target)| {
                        let target = match target {
                            FileTarget::Rename(output) => FileTarget::Rename(fill(output)),
                            FileTarget::ExtractList(list) => {
                                FileTarget::ExtractList(list.iter().map(|m| fill(m)).collect())
                            }
                            FileTarget::ExtractMap(pairs) => FileTarget::ExtractMap(map(pairs)),
                            FileTarget::Selected(selected) => {
                                FileTarget::Selected(selected.clone())
                            }
                        };
                        (fill(input), target)
                    })
                    .collect(),
            ),
        })
        .collect()
}

/// The members one declared archive member matched, each mapped to where it landed.
///
/// A folder's files share a source folder and an output folder, so the lockfile writes them as
/// `{ "from", "to", "files" }` with each path relative to both. Pairs that don't share them are
/// written one by one. Both forms read back the same.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placed(pub IndexMap<String, String>);

impl std::ops::Deref for Placed {
    type Target = IndexMap<String, String>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Placed {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum PlacedForm {
    Folder(PlacedFolder),
    Pairs(IndexMap<String, String>),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PlacedFolder {
    from: String,
    to: String,
    files: Vec<String>,
}

impl Placed {
    /// The source and output folders every pair shares, when there are at least two pairs.
    fn folders<'a>(&'a self) -> Option<(&'a str, &'a str)> {
        if self.len() < 2 {
            return None;
        }
        let mut sources = self.keys();
        let first = sources.next()?;
        let common = sources.fold(first.len(), |len, source| {
            first
                .bytes()
                .zip(source.bytes())
                .take(len)
                .take_while(|(a, b)| a == b)
                .count()
        });
        // Bytes, since `common` may fall inside a character. A cut after `/` never does.
        let cut = first.as_bytes()[..common]
            .iter()
            .rposition(|&byte| byte == b'/')
            .map_or(0, |slash| slash + 1);
        let from = &first[..cut];
        let to_of = |(source, output): (&'_ String, &'a String)| -> Option<&'a str> {
            output.strip_suffix(&source[from.len()..])
        };
        let to = to_of(self.first()?)?;
        let shared =
            (to.is_empty() || to.ends_with('/')) && self.iter().all(|pair| to_of(pair) == Some(to));
        shared.then_some((from, to))
    }
}

impl Serialize for Placed {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.folders() {
            Some((from, to)) => PlacedForm::Folder(PlacedFolder {
                from: from.to_owned(),
                to: to.to_owned(),
                files: self
                    .keys()
                    .map(|source| source[from.len()..].to_owned())
                    .collect(),
            }),
            None => PlacedForm::Pairs(self.0.clone()),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Placed {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(match PlacedForm::deserialize(deserializer)? {
            PlacedForm::Folder(folder) => folder
                .files
                .into_iter()
                .map(|file| {
                    (
                        format!("{}{file}", folder.from),
                        format!("{}{file}", folder.to),
                    )
                })
                .collect(),
            PlacedForm::Pairs(pairs) => pairs,
        }))
    }
}

impl FileTarget {
    /// The archive members this target selects, as input→output pairs.
    ///
    /// Returns `None` for [`FileTarget::Rename`], which is not an extraction.
    #[must_use]
    pub fn extraction_pairs(&self) -> Option<Vec<(String, String)>> {
        match self {
            Self::Rename(_) => None,
            Self::ExtractList(list) => Some(list.iter().map(|e| (e.clone(), e.clone())).collect()),
            Self::ExtractMap(map) => {
                Some(map.iter().map(|(i, o)| (i.clone(), o.clone())).collect())
            }
            Self::Selected(declared) => Some(
                declared
                    .values()
                    .flat_map(|matched| matched.iter().map(|(i, o)| (i.clone(), o.clone())))
                    .collect(),
            ),
        }
    }
}

/// One element of a dependency's `files` array.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum FileEntry {
    /// `"dist/coloris.min.js"` - save under its basename.
    Simple(String),
    /// `{ "dist/coloris.min.js": "coloris.js" }` - one or more explicit input→output pairs.
    Mapped(IndexMap<String, FileTarget>),
}

/// The input keys of one `files` element.
fn entry_inputs(entry: &FileEntry) -> Box<dyn Iterator<Item = &str> + '_> {
    match entry {
        FileEntry::Simple(input) => Box::new(std::iter::once(input.as_str())),
        FileEntry::Mapped(map) => Box::new(map.keys().map(String::as_str)),
    }
}

/// The first input `files` lists twice, unless both times as a map of archive members.
///
/// Member maps of one archive are joined into one extraction. Any other repeat would download a
/// file the lockfile never records, since the lock keeps one target per input.
fn repeated_input(files: &[FileEntry]) -> Option<&str> {
    let mut seen = std::collections::HashMap::new();
    files
        .iter()
        .flat_map(|entry| -> Box<dyn Iterator<Item = (&str, bool)> + '_> {
            match entry {
                FileEntry::Simple(input) => Box::new(std::iter::once((input.as_str(), false))),
                FileEntry::Mapped(map) => Box::new(map.iter().map(|(input, target)| {
                    (input.as_str(), matches!(target, FileTarget::ExtractMap(_)))
                })),
            }
        })
        .find(|&(input, members)| {
            seen.insert(input, members)
                .is_some_and(|earlier| !(earlier && members))
        })
        .map(|(input, _)| input)
}

/// Why a release asset pattern in `entry` cannot be used, with its key.
///
/// A pattern must compile, and it must name the file it saves, since the asset it matches
/// changes from release to release.
fn asset_pattern_problem(entry: &FileEntry) -> Option<(&str, String)> {
    let named = matches!(entry, FileEntry::Mapped(_));
    entry_inputs(entry)
        .filter(|input| is_release_path(input) && is_asset_pattern(input))
        .find_map(|input| {
            let pattern = strip_release_prefix(&replace_version(input, "1.0.0"));
            if let Err(error) = asset_matcher(&pattern) {
                return Some((input, format!("is not a valid glob ({error})")));
            }
            (!named).then(|| {
                let reason = "is a release asset pattern, so it needs a name to save the asset as";
                (input, reason.to_owned())
            })
        })
}

/// A single input→output pair, after flattening the `files` array.
///
/// Mirrors the reference implementation's `flatFilesArray`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSpec {
    pub input: String,
    pub output: FileTarget,
}

/// Flattens a `files` array into ordered input→output pairs. Archive member maps for
/// the same input are joined so several registry flavors can share a download.
#[must_use]
pub fn flatten_files(files: &[FileEntry]) -> Vec<FileSpec> {
    let mut out = Vec::with_capacity(files.len());
    for entry in files {
        match entry {
            FileEntry::Simple(input) => out.push(FileSpec {
                output: FileTarget::Rename(basename(input)),
                input: input.clone(),
            }),
            FileEntry::Mapped(map) => out.extend(map.iter().map(|(input, output)| FileSpec {
                input: input.clone(),
                output: output.clone(),
            })),
        }
    }
    let mut archives = IndexMap::<String, IndexMap<String, String>>::new();
    for spec in &mut out {
        if let FileTarget::ExtractMap(members) = &mut spec.output {
            archives
                .entry(spec.input.clone())
                .or_default()
                .extend(std::mem::take(members));
        }
    }
    out.retain_mut(|spec| {
        if let FileTarget::ExtractMap(members) = &mut spec.output {
            let Some(combined) = archives.shift_remove(&spec.input) else {
                return false;
            };
            *members = combined;
        }
        true
    });
    for spec in &mut out {
        match &mut spec.output {
            FileTarget::Rename(output) if !is_selection(&spec.input) => {
                if let Some(file) = into_folder(output, &spec.input) {
                    *output = file;
                }
            }
            FileTarget::ExtractMap(members) => {
                for (member, output) in members.iter_mut() {
                    if is_member_selection(member) {
                        continue;
                    }
                    if let Some(file) = into_folder(output, member) {
                        *output = file;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The file a single file saves as when its destination is a folder, one ending in `/` or
/// naming `.`. The file keeps its own name inside that folder.
///
/// `None` for a destination that names a file, or a source whose name is a placeholder.
fn into_folder(output: &str, input: &str) -> Option<String> {
    let folder = if output == "." {
        ""
    } else {
        output.strip_suffix(['/', '\\'])?
    };
    let folder = folder.trim_start_matches("./");
    let folder = if folder == "." { "" } else { folder };
    let name = basename(input);
    if name.starts_with('{') && name.ends_with('}') {
        return None;
    }
    Some(if folder.is_empty() {
        name
    } else {
        format!("{folder}/{name}")
    })
}

/// The `files` key a `url` dependency's own download goes under.
const URL_KEY: &str = "{url}";

/// Whether a `url` dependency's file input names a URL, once `{url}` is expanded.
fn is_url_input(input: &str, url: &str) -> bool {
    is_http_url(&expand_url(input, url))
}

/// Expands a `url` dependency's short `files` into the full form, keyed by `{url}`.
///
/// The short form names no URL and describes the `{url}` download alone. A string is the name it
/// saves under, and a map takes archive members to names. Returns `None` for any other `files`.
#[must_use]
pub fn expand_url_files(files: &[FileEntry], url: &str) -> Option<Vec<FileEntry>> {
    // A `{release}/` key is a mistaken release asset, so it gets the "not a URL" error.
    let short_key = |key: &str| !is_url_input(key, url) && !key.starts_with("{release}");
    let target = match files {
        [FileEntry::Simple(output)] if short_key(output) => FileTarget::Rename(output.clone()),
        [FileEntry::Mapped(map)] if !map.is_empty() && map.keys().all(|key| short_key(key)) => {
            let members = map
                .iter()
                .map(|(member, target)| match target {
                    FileTarget::Rename(output) => Some((member.clone(), output.clone())),
                    FileTarget::ExtractList(_)
                    | FileTarget::ExtractMap(_)
                    | FileTarget::Selected(_) => None,
                })
                .collect::<Option<IndexMap<_, _>>>()?;
            FileTarget::ExtractMap(members)
        }
        _ => return None,
    };
    Some(vec![FileEntry::Mapped(IndexMap::from([(
        URL_KEY.to_owned(),
        target,
    )]))])
}

/// `files` as a config entry writes it.
///
/// A `url` dependency that downloads only `{url}` gets the short form, when it reads back the same.
#[must_use]
pub fn files_config_value(files: &[FileEntry], url: Option<&str>) -> serde_json::Value {
    let full = || serde_json::to_value(files).unwrap_or_default();
    let Some(url) = url else {
        return full();
    };
    let [FileEntry::Mapped(map)] = files else {
        return full();
    };
    let short = match (map.len(), map.get(URL_KEY)) {
        (1, Some(FileTarget::Rename(output))) => FileEntry::Simple(output.clone()),
        (1, Some(FileTarget::ExtractMap(members))) => FileEntry::Mapped(
            members
                .iter()
                .map(|(member, output)| (member.clone(), FileTarget::Rename(output.clone())))
                .collect(),
        ),
        _ => return full(),
    };
    let short = [short];
    if expand_url_files(&short, url).as_deref() == Some(files) {
        serde_json::to_value(&short[0]).unwrap_or_default()
    } else {
        full()
    }
}

/// Whether an output name or archive member holds `{version}` or `{tag}`.
fn target_uses_version(target: &FileTarget) -> bool {
    match target {
        FileTarget::Rename(output) => uses_version(output),
        FileTarget::ExtractList(members) => members.iter().any(|m| uses_version(m)),
        FileTarget::ExtractMap(members) => members
            .iter()
            .any(|(member, output)| uses_version(member) || uses_version(output)),
        FileTarget::Selected(declared) => declared.keys().any(|m| uses_version(m)),
    }
}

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

/// Where a `url` dependency's latest version comes from, written as `latest`.
///
/// A string is the page's URL. The object form adds how to read the version out of the page:
/// `regex` picks it out of text, `selector` picks the element that holds it, and `json` points at
/// a JSON value. `find` reads other values beside the version, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Latest {
    pub url: Option<String>,
    pub regex: Option<String>,
    pub selector: Option<String>,
    pub json: Option<String>,
    pub find: IndexMap<String, Lookup>,
}

/// The fields `latest` takes in its object form.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LatestFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    regex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    json: Option<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    find: IndexMap<String, Lookup>,
}

/// Placeholders vendor fills itself, which a found value may not take the name of.
const RESERVED_VALUE_NAMES: [&str; 9] = [
    "version",
    "value",
    "tag",
    "url",
    "release",
    "vendorFolder",
    "target",
    "ext",
    "exe",
];

impl Latest {
    /// The keys the object form takes.
    pub const KEYS: [&'static str; 5] = ["url", "regex", "selector", "json", "find"];

    /// The keys a `find` lookup takes.
    pub const LOOKUP_KEYS: [&'static str; 4] = ["url", "regex", "selector", "json"];

    /// The `latest` a resolved source was read from, or `None` when it has none.
    #[must_use]
    pub fn of(source: &UrlSource) -> Option<Self> {
        let latest = Self {
            url: source.version_url.clone(),
            regex: source.version_regex.clone(),
            selector: source.version_selector.clone(),
            json: source.version_json_pointer.clone(),
            find: source.find.clone(),
        };
        (latest != Self::default()).then_some(latest)
    }

    /// Fills each unset key from `defaults`.
    ///
    /// `selector` and `json` are one choice, so a default fills them only when neither is set.
    /// `find` gains each default lookup it doesn't name.
    fn fill_from(&mut self, defaults: &Self) {
        if self.url.is_none() {
            self.url.clone_from(&defaults.url);
        }
        if self.regex.is_none() {
            self.regex.clone_from(&defaults.regex);
        }
        if self.selector.is_none() && self.json.is_none() {
            self.selector.clone_from(&defaults.selector);
            self.json.clone_from(&defaults.json);
        }
        for (key, lookup) in &defaults.find {
            self.find
                .entry(key.clone())
                .or_insert_with(|| lookup.clone());
        }
    }

    /// Clears each key whose value `defaults` already supplies.
    fn strip(&mut self, defaults: &Self) {
        if self.url == defaults.url {
            self.url = None;
        }
        if self.regex == defaults.regex {
            self.regex = None;
        }
        if self.selector == defaults.selector && self.json == defaults.json {
            self.selector = None;
            self.json = None;
        }
        self.find
            .retain(|key, lookup| defaults.find.get(key) != Some(lookup));
    }

    /// The source a `url` dependency downloads from, with this as where its version comes from.
    #[must_use]
    pub fn source(&self, url: String) -> UrlSource {
        UrlSource {
            url,
            version_url: self.url.clone(),
            version_regex: self.regex.clone().filter(|r| !r.is_empty()),
            version_selector: self.selector.clone(),
            version_json_pointer: self.json.clone(),
            find: self.find.clone(),
            ..UrlSource::default()
        }
    }
}

impl Serialize for Latest {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self {
                url: Some(url),
                regex: None,
                selector: None,
                json: None,
                find,
            } if find.is_empty() => url.serialize(serializer),
            Self {
                url,
                regex,
                selector,
                json,
                find,
            } => LatestFields {
                url: url.clone(),
                regex: regex.clone(),
                selector: selector.clone(),
                json: json.clone(),
                find: find.clone(),
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Latest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Form {
            Url(String),
            Fields(LatestFields),
        }

        Ok(match Form::deserialize(deserializer)? {
            Form::Url(url) => Self {
                url: Some(url),
                ..Self::default()
            },
            Form::Fields(fields) => Self {
                url: fields.url,
                regex: fields.regex,
                selector: fields.selector,
                json: fields.json,
                find: fields.find,
            },
        })
    }
}

/// Checks the `find` lookups of a `url` dependency's `latest`.
#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "`{url}` is a config placeholder"
)]
fn validate_find(name: &str, latest: &Latest, version_url: Option<&str>) -> Result<()> {
    // A named group fills a placeholder too, so it may not take one vendor fills.
    if let Some(group) = latest
        .regex
        .as_deref()
        .and_then(|regex| fancy_regex::Regex::new(regex).ok())
        .and_then(|regex| {
            regex
                .capture_names()
                .flatten()
                .find(|group| {
                    !matches!(*group, "version" | "value") && RESERVED_VALUE_NAMES.contains(group)
                })
                .map(str::to_owned)
        })
    {
        return Err(VendorError::InvalidVersionRegexGroup {
            name: name.to_owned(),
            group,
        });
    }
    for (key, lookup) in &latest.find {
        let refuse = |reason: &str| {
            Err(VendorError::InvalidFindKey {
                name: name.to_owned(),
                key: key.clone(),
                reason: reason.to_owned(),
            })
        };
        let identifier = key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !identifier {
            return refuse("is not a placeholder name. Use letters, digits and _");
        }
        if RESERVED_VALUE_NAMES.contains(&key.as_str()) {
            return refuse("is a placeholder vendor fills itself");
        }
        if let Some(url) = &lookup.url
            && !is_http_url(url)
            && !url.starts_with("{url}")
        {
            return refuse("has a url that is not http(s) and does not start with {url}");
        }
        if lookup.url.is_none() && version_url.is_none_or(is_git_url) {
            return refuse("needs a url, because 'latest' reads no page it could search");
        }
        if lookup
            .regex
            .as_deref()
            .is_some_and(|regex| fancy_regex::Regex::new(regex).is_err())
        {
            return refuse("has a regex that is not valid");
        }
        if lookup
            .selector
            .as_deref()
            .is_some_and(|selector| VersionSelector::parse(selector).is_none())
        {
            return refuse("has a selector that is not valid");
        }
        if lookup.selector.is_some() && lookup.json.is_some() {
            return refuse("sets both selector and json; keep one");
        }
    }
    Ok(())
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
        let Some(value) = &self.install else {
            return Ok(None);
        };
        serde_json::from_value::<InstallKey>(value.clone())
            .map(|key| key.options())
            .map_err(|_| VendorError::InvalidInstallerKey {
                name: name.to_owned(),
            })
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

    /// Checks that fonts land where the system looks for them. Windows loads a font from any
    /// folder, while Linux and macOS read only the user font folder.
    fn validate_fonts(&self, name: &str) -> Result<()> {
        if self.installs_fonts() && self.vendor_folder.is_some() && !cfg!(windows) {
            return Err(VendorError::FontFolderMoved {
                name: name.to_owned(),
            });
        }
        Ok(())
    }

    /// Checks that `bin` names files to link without replacing any the dependency writes.
    fn validate_bin(&self, name: &str) -> Result<()> {
        let Some(bin) = self.bin.as_deref().filter(|bin| !bin.is_empty()) else {
            return Ok(());
        };
        if self.installs_fonts() {
            return Err(VendorError::InvalidBin {
                name: name.to_owned(),
                entry: bin[0].clone(),
                reason: "has nothing to link, because fonts are not commands".to_owned(),
            });
        }
        if self.installer(name)?.is_some() {
            return Err(VendorError::InvalidBin {
                name: name.to_owned(),
                entry: bin[0].clone(),
                reason: "has nothing to link, because an installer keeps no files".to_owned(),
            });
        }
        let outputs = flat_files(&config_files_to_lock_files(
            self.files.as_deref().unwrap_or_default(),
            "",
        ));
        crate::bin_links::check(name, bin, &outputs)
    }

    /// Checks that an installer entry downloads exactly one file, the one that runs.
    fn validate_installer(&self, name: &str, files: &[FileEntry]) -> Result<()> {
        let Some(options) = self.installer(name)? else {
            return Ok(());
        };
        if options.kind == Some(crate::installer::InstallerKind::Package)
            && (!options.args.is_empty() || options.scope.is_some() || options.relaunch.is_some())
        {
            return Err(VendorError::PackageOptions {
                name: name.to_owned(),
            });
        }
        let files = config_files_to_lock_files(files, "");
        let count = flat_files(&files).len();
        if count == 1 {
            Ok(())
        } else {
            Err(VendorError::InstallerNeedsOneFile {
                name: name.to_owned(),
                count,
            })
        }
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

    /// Validates the fields needed to sync a dependency.
    ///
    /// # Errors
    ///
    /// Returns the `Invalid*Key` variant naming the offending config key.
    pub fn validate(&self, name: &str) -> Result<()> {
        if let Some(input) = repeated_input(self.files.as_deref().unwrap_or_default()) {
            return Err(VendorError::RepeatedFile {
                name: name.to_owned(),
                input: input.to_owned(),
            });
        }
        self.validate_bin(name)?;
        if !self.shortcuts(name)?.is_empty() && self.installer(name)?.is_some() {
            return Err(VendorError::ShortcutWithInstaller {
                name: name.to_owned(),
            });
        }
        self.validate_fonts(name)?;
        if let Some(url) = &self.url {
            if self.repository.is_some() {
                return Err(VendorError::RepositoryAndUrl {
                    name: name.to_owned(),
                });
            }
            return self.validate_url(name, url);
        }
        if !self.repository.as_deref().is_some_and(is_github_url) {
            return Err(VendorError::InvalidRepositoryKey {
                name: name.to_owned(),
            });
        }
        if self.files.as_ref().is_none_or(Vec::is_empty) {
            return Err(VendorError::InvalidFilesKey {
                name: name.to_owned(),
            });
        }
        let files = self.files.as_deref().unwrap_or_default();
        self.validate_selections(name, files, true)?;
        if let Some(key) = files
            .iter()
            .flat_map(entry_inputs)
            .find(|input| input.ends_with('/') && is_release_path(input))
        {
            return Err(VendorError::InvalidSelection {
                name: name.to_owned(),
                key: key.to_owned(),
                reason: "is a folder inside a release, which vendor cannot list yet".to_owned(),
            });
        }
        if let Some((key, reason)) = files.iter().find_map(asset_pattern_problem) {
            return Err(VendorError::InvalidSelection {
                name: name.to_owned(),
                key: key.to_owned(),
                reason,
            });
        }
        if matches!(self.hash_version_file, Some(HashVersionFile::Flag(true)))
            && files
                .first()
                .is_none_or(|first| entry_inputs(first).next().is_none_or(is_selection))
        {
            return Err(VendorError::HashVersionFileNeedsFile {
                name: name.to_owned(),
            });
        }
        // `fancy_regex`, not `regex`: users write JavaScript patterns, which may use
        // lookaround (the reference README suggests `^v(?!.*-(?:alpha|beta)).*`).
        if let Some(regex) = self.release_regex.as_deref()
            && !regex.is_empty()
            && fancy_regex::Regex::new(regex).is_err()
        {
            return Err(VendorError::InvalidReleaseRegexKey {
                name: name.to_owned(),
            });
        }
        if self.latest.is_some() {
            return Err(VendorError::KeyNeedsOtherMode {
                name: name.to_owned(),
                key: "latest",
                needs: "url",
            });
        }
        self.validate_installer(name, self.files.as_deref().unwrap_or_default())
    }

    /// The checks for a `url` dependency, whose files are URLs rather than repository paths.
    fn validate_url(&self, name: &str, url: &str) -> Result<()> {
        let name = || name.to_owned();
        if !is_http_url(url) {
            return Err(VendorError::InvalidUrlKey { name: name() });
        }
        let (files, mentions_version) = self.checked_url_files(&name(), url)?;
        let hashes = match &self.hash_version_file {
            None | Some(HashVersionFile::Flag(false)) => false,
            Some(HashVersionFile::Path(path)) => !path.is_empty(),
            Some(HashVersionFile::Flag(true)) => true,
        };
        let release_regex = self.release_regex.as_deref().is_some_and(|r| !r.is_empty());
        for (key, set) in [("hashVersionFile", hashes), ("releaseRegex", release_regex)] {
            if set {
                return Err(VendorError::KeyNeedsOtherMode {
                    name: name(),
                    key,
                    needs: "repository",
                });
            }
        }
        let latest = self.latest.clone().unwrap_or_default();
        // `{url}` is expanded first, so the version can come from the downloaded file itself.
        let version_url = latest.url.as_deref().map(|v| expand_url(v, url));
        if version_url.as_deref().is_some_and(|v| !is_http_url(v)) {
            return Err(VendorError::InvalidVersionUrlKey { name: name() });
        }
        if version_url.as_deref().is_some_and(uses_version) {
            return Err(VendorError::VersionUrlUsesVersion { name: name() });
        }
        if let Some(regex) = latest.regex.as_deref()
            && fancy_regex::Regex::new(regex).is_err()
        {
            return Err(VendorError::InvalidVersionRegexKey { name: name() });
        }
        if latest.regex.is_some() && version_url.is_none() {
            return Err(VendorError::RegexNeedsVersionUrl { name: name() });
        }
        if latest
            .selector
            .as_deref()
            .is_some_and(|selector| VersionSelector::parse(selector).is_none())
        {
            return Err(VendorError::InvalidVersionSelectorKey { name: name() });
        }
        if latest.selector.is_some() && latest.json.is_some() {
            return Err(VendorError::SelectorAndJsonPointer { name: name() });
        }
        let page_only = [
            ("selector", latest.selector.is_some()),
            ("json", latest.json.is_some()),
        ];
        if let Some((key, _)) = page_only.iter().find(|(_, set)| *set)
            && version_url.as_deref().is_none_or(is_git_url)
        {
            return Err(VendorError::KeyNeedsPage { name: name(), key });
        }

        validate_find(&name(), &latest, version_url.as_deref())?;

        let versioned =
            self.version.as_deref().is_some_and(|v| !v.is_empty()) || latest.url.is_some();
        if mentions_version && !versioned {
            return Err(VendorError::UrlNeedsVersion { name: name() });
        }
        self.validate_selections(&name(), &files, false)?;
        self.validate_installer(&name(), &files)
    }

    /// Checks the folders and patterns among `files`, which an installer cannot take.
    fn validate_selections(&self, name: &str, files: &[FileEntry], repository: bool) -> Result<()> {
        // The nested form is how the lockfile records a selection, not something to write.
        let lock_only = files.iter().any(|entry| {
            matches!(entry, FileEntry::Mapped(map)
                if map.values().any(|target| matches!(target, FileTarget::Selected(_))))
        });
        if lock_only {
            return Err(VendorError::InvalidFilesKey {
                name: name.to_owned(),
            });
        }
        // A stand-in version, since the real one may not be known yet. An empty one would turn a
        // folder named `{tag}/` into `/`.
        let chosen =
            Selections::of(files, "1.0.0", repository).map_err(|invalid| invalid.named(name))?;
        if self.installer(name)?.is_some() {
            let archive_member = chosen.archives.iter().flat_map(|archive| {
                archive
                    .members
                    .iter()
                    .filter(|(_, member)| matches!(member, Member::Selected(_)))
                    .map(|(member, _)| member)
            });
            let selected = chosen
                .repo
                .iter()
                .map(|selection| &selection.key)
                .chain(archive_member)
                .next();
            if let Some(key) = selected {
                return Err(VendorError::InstallerSelects {
                    name: name.to_owned(),
                    key: key.clone(),
                });
            }
        }
        Ok(())
    }

    /// `files` of a `url` dependency in the full form, and whether they use the version.
    fn checked_url_files(&self, name: &str, url: &str) -> Result<(Vec<FileEntry>, bool)> {
        let name = || name.to_owned();
        let Some(files) = self.files.clone().filter(|f| !f.is_empty()) else {
            return Err(VendorError::InvalidFilesKey { name: name() });
        };
        let inputs = || {
            files.iter().flat_map(|entry| match entry {
                FileEntry::Simple(input) => vec![input],
                FileEntry::Mapped(map) => map.keys().collect(),
            })
        };
        let files = match expand_url_files(&files, url) {
            Some(full) => full,
            // Names no URL, so it was meant as the short form.
            None if !inputs().any(|i| is_url_input(i, url) || i.starts_with("{release}")) => {
                return Err(VendorError::UrlFilesShortForm { name: name() });
            }
            None => files,
        };
        // The lockfile names every file before anything is downloaded, so each input needs an
        // explicit output name. A URL's last segment is often a version or a bare `download`.
        let mut mentions_version = uses_version(url);
        for entry in &files {
            let map = match entry {
                FileEntry::Simple(input) if !is_url_input(input, url) => {
                    return Err(VendorError::UrlFileNotUrl {
                        name: name(),
                        input: input.clone(),
                    });
                }
                FileEntry::Simple(input) => {
                    return Err(VendorError::UrlFileNeedsName {
                        name: name(),
                        input: input.clone(),
                    });
                }
                FileEntry::Mapped(map) => map,
            };
            for (input, target) in map {
                if !is_http_url(&expand_url(input, url)) {
                    return Err(VendorError::UrlFileNotUrl {
                        name: name(),
                        input: input.clone(),
                    });
                }
                mentions_version |= uses_version(input) || target_uses_version(target);
            }
        }
        Ok((files, mentions_version))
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

        let installer = self.installer(&name)?;
        let shortcuts = self.shortcuts(&name)?;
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
            installer,
            fonts: self.installs_fonts(),
            shortcuts,
            shortcut: self.shortcut.clone(),
            aliases: self.alias.clone().unwrap_or_default().0,
            bin: self.bin.clone().unwrap_or_default(),
        })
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
    /// Run the downloaded file as an installer, with these options.
    pub installer: Option<InstallerOptions>,
    /// Install the files as fonts, in the user font folder.
    pub fonts: bool,
    /// Menu shortcuts to write once the files are in place.
    pub shortcuts: Vec<crate::shortcuts::Shortcut>,
    /// The `shortcut` key as written, for writing the entry back.
    pub shortcut: Option<serde_json::Value>,
    /// Other names a command accepts for this dependency.
    pub aliases: Vec<String>,
    /// Installed files to expose as commands at the top of the dependency folder.
    pub bin: Vec<String>,
}

impl Dependency {
    /// The `vendorFolder` that places this dependency: its own, else the user font folder for
    /// fonts.
    #[must_use]
    pub fn folder_key(&self) -> Option<&str> {
        self.vendor_folder
            .as_deref()
            .or_else(|| self.fonts.then_some(crate::fonts::FONT_FOLDER))
    }

    /// The links `bin` writes into the dependency folder on this platform.
    #[must_use]
    pub fn links(&self) -> Vec<crate::bin_links::Link> {
        crate::bin_links::links(&self.bin)
    }

    /// Where a person can look the dependency up: its repository, or its `url`'s site while the
    /// `url` still holds a placeholder.
    #[must_use]
    pub fn link(&self) -> Cow<'_, str> {
        browsable_url(&self.repository)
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
mod tests {
    use super::{Aliases, FileEntry, FileTarget, HashVersionFile, RawDependency, flatten_files};

    fn dep(json: &str) -> RawDependency {
        serde_json::from_str(json).expect("valid dependency")
    }

    #[test]
    fn alias_reads_a_string_or_a_list() {
        assert_eq!(
            dep(r#"{"alias": "rg"}"#).alias,
            Some(Aliases(vec!["rg".into()]))
        );
        assert_eq!(
            dep(r#"{"alias": ["rg", "grep2"]}"#).alias,
            Some(Aliases(vec!["rg".into(), "grep2".into()]))
        );
    }

    #[test]
    fn alias_writes_one_name_as_a_string_and_several_as_a_list() {
        let one = RawDependency {
            alias: Some(Aliases(vec!["rg".into()])),
            ..RawDependency::default()
        };
        assert_eq!(
            one.config_value().unwrap()["alias"],
            serde_json::json!("rg")
        );
        let many = RawDependency {
            alias: Some(Aliases(vec!["a".into(), "b".into()])),
            ..RawDependency::default()
        };
        assert_eq!(
            many.config_value().unwrap()["alias"],
            serde_json::json!(["a", "b"])
        );
    }

    #[test]
    fn resolve_carries_the_aliases() {
        let entry =
            dep(r#"{"repository": "https://github.com/a/b", "files": ["x"], "alias": "bee"}"#);
        assert_eq!(entry.resolve("b").unwrap().aliases, ["bee"]);
    }

    #[test]
    fn files_accepts_a_bare_string() {
        let d = dep(r#"{"files": "a/b.txt"}"#);
        assert_eq!(
            d.files.as_deref(),
            Some(&[FileEntry::Simple("a/b.txt".to_owned())][..])
        );
    }

    #[test]
    fn file_shorthands_match_arrays_and_produce_the_same_lock() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../vendorfiles.schema.json")).unwrap();
        let validator = jsonschema::draft202012::new(&schema).unwrap();
        for files in [
            serde_json::json!("LICENSE"),
            serde_json::json!({"LICENSE": "../licenses/COLORIS_LICENSE"}),
            serde_json::json!({
                "LICENSE": "COPYING",
                "{release}/a.zip": ["one"],
                "{release}/b.zip": {"in": "out"}
            }),
        ] {
            let raw = serde_json::json!({
                "repository": "https://github.com/a/b", "files": files,
                "hashVersionFile": true
            });
            let single: RawDependency = serde_json::from_value(raw.clone()).unwrap();
            let mut wrapped = raw.clone();
            wrapped["files"] = serde_json::json!([files]);
            let array: RawDependency = serde_json::from_value(wrapped.clone()).unwrap();
            single.validate("b").unwrap();
            assert_eq!(single.files, array.files);
            let single = single.resolve("b").unwrap();
            let array = array.resolve("b").unwrap();
            assert_eq!(
                single.hash_version_target().unwrap(),
                Some("LICENSE".into())
            );
            assert_eq!(
                crate::lockfile::config_files_to_lock_files(&single.files, "v1"),
                crate::lockfile::config_files_to_lock_files(&array.files, "v1")
            );
            for entry in [raw, wrapped] {
                assert!(
                    validator.is_valid(&serde_json::json!({"vendorDependencies": {"b": entry}}))
                );
                for key in ["default", "defaultVendorOptions"] {
                    assert!(validator.is_valid(&serde_json::json!({
                        "vendorDependencies": {}, key: {"files": entry["files"]}
                    })));
                }
            }
        }
    }

    #[test]
    fn schema_and_validation_reject_malformed_file_selections() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../vendorfiles.schema.json")).unwrap();
        let validator = jsonschema::draft202012::new(&schema).unwrap();
        for files in [
            "null",
            "true",
            "42",
            "[]",
            "[null]",
            "[[\"LICENSE\"]]",
            r#"{"LICENSE": null}"#,
            r#"{"LICENSE": false}"#,
            r#"{"LICENSE": 42}"#,
            r#"{"LICENSE": "COPYING", "bad": 42}"#,
            r#"{"{release}/a.zip": ["one", {"two": "out"}]}"#,
            r#"{"{release}/a.zip": {"one": ["out"]}}"#,
        ] {
            let value: serde_json::Value = serde_json::from_str(files).unwrap();
            for selection in [value.clone(), serde_json::json!([value])] {
                let entry = serde_json::json!({
                    "repository": "https://github.com/a/b", "files": selection
                });
                let raw: RawDependency = serde_json::from_value(entry.clone()).unwrap();
                assert!(raw.validate("b").is_err(), "accepted {selection}");
                assert!(
                    !validator.is_valid(&serde_json::json!({"vendorDependencies": {"b": entry}})),
                    "schema accepted {selection}"
                );
                // Defaults use the same schema, without the required dependency fields.
                assert!(
                    !validator.is_valid(&serde_json::json!({
                        "vendorDependencies": {}, "default": {"files": selection}
                    })),
                    "defaults schema accepted {selection}"
                );
            }
        }
    }

    #[test]
    fn empty_mappings_and_archive_selections_remain_valid() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../vendorfiles.schema.json")).unwrap();
        let validator = jsonschema::draft202012::new(&schema).unwrap();
        for files in [
            serde_json::json!({}),
            serde_json::json!({"{release}/a.zip": []}),
            serde_json::json!({"{release}/a.zip": {}}),
        ] {
            for selection in [files.clone(), serde_json::json!([files])] {
                let entry = serde_json::json!({
                    "repository": "https://github.com/a/b", "files": selection
                });
                let raw: RawDependency = serde_json::from_value(entry.clone()).unwrap();
                raw.validate("b").unwrap();
                let locked = crate::lockfile::config_files_to_lock_files(&raw.files.unwrap(), "v1");
                assert_eq!(crate::lockfile::flat_files(&locked), Vec::<String>::new());
                assert!(
                    validator.is_valid(&serde_json::json!({"vendorDependencies": {"b": entry}}))
                );
            }
        }
    }

    #[test]
    fn mapping_defaults_work_in_every_config_format() {
        use crate::config::ConfigFormat;
        for (format, text) in [
            (
                ConfigFormat::Json,
                r#"{"files":{"zeta":"COPYING","alpha":"a"}}"#,
            ),
            (ConfigFormat::Yml, "files:\n  zeta: COPYING\n  alpha: a\n"),
            (
                ConfigFormat::Toml,
                "files = { zeta = 'COPYING', alpha = 'a' }\n",
            ),
        ] {
            let value = format.parse(text, std::path::Path::new("vendor")).unwrap();
            let defaults: super::DefaultOptions = serde_json::from_value(value.clone()).unwrap();
            let direct: RawDependency = serde_json::from_value(value).unwrap();
            let mut inherited = RawDependency::default();
            inherited.apply_defaults(&defaults);
            assert_eq!(inherited.files, direct.files);
            assert_eq!(
                flatten_files(inherited.files.as_ref().unwrap())[0].output,
                FileTarget::Rename("COPYING".into())
            );
            let flat = flatten_files(inherited.files.as_ref().unwrap());
            assert_eq!(
                flat.iter()
                    .map(|file| file.input.as_str())
                    .collect::<Vec<_>>(),
                ["zeta", "alpha"]
            );
            inherited.repository = Some("https://github.com/a/b".into());
            inherited.hash_version_file = Some(HashVersionFile::Flag(true));
            assert_eq!(
                inherited
                    .resolve("b")
                    .unwrap()
                    .hash_version_target()
                    .unwrap(),
                Some("zeta".into())
            );
            let mut explicit = dep(r#"{"files":"README.md"}"#);
            explicit.apply_defaults(&defaults);
            assert_eq!(explicit.files, dep(r#"{"files":["README.md"]}"#).files);
        }
    }

    #[test]
    fn file_targets_discriminate_by_shape() {
        let d = dep(r#"{"files": [{"x": "y", "a.zip": ["one"], "b.zip": {"in": "out"}}]}"#);
        let FileEntry::Mapped(map) = &d.files.as_ref().unwrap()[0] else {
            panic!("expected a mapped entry");
        };
        assert_eq!(map["x"], FileTarget::Rename("y".to_owned()));
        assert_eq!(
            map["a.zip"],
            FileTarget::ExtractList(vec!["one".to_owned()])
        );
        let FileTarget::ExtractMap(inner) = &map["b.zip"] else {
            panic!("expected an extract map");
        };
        assert_eq!(inner["in"], "out");
    }

    #[test]
    fn flatten_preserves_declaration_order() {
        let d = dep(r#"{"files": ["a/one.txt", {"b": "c", "d": "e"}]}"#);
        let flat = flatten_files(d.files.as_ref().unwrap());
        let inputs: Vec<_> = flat.iter().map(|f| f.input.as_str()).collect();
        assert_eq!(inputs, ["a/one.txt", "b", "d"]);
        assert_eq!(flat[0].output, FileTarget::Rename("one.txt".to_owned()));
    }

    #[test]
    fn a_single_file_keeps_its_name_inside_a_folder_destination() {
        let d = dep(
            r#"{"files": [{"a/LICENSE": "docs/", "b/README": "./", "COPYING": ".", "x": "y"},
                {"t.zip": {"t/rg.exe": "bin/", "t/a": "./", "t/*.txt": "./", "t/doc/": "doc/"}}]}"#,
        );
        let flat = flatten_files(d.files.as_ref().unwrap());
        let renamed: Vec<_> = flat[..4]
            .iter()
            .map(|spec| match &spec.output {
                FileTarget::Rename(output) => output.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(renamed, ["docs/LICENSE", "README", "COPYING", "y"]);
        let FileTarget::ExtractMap(members) = &flat[4].output else {
            panic!("expected an extract map");
        };
        assert_eq!(members["t/rg.exe"], "bin/rg.exe");
        assert_eq!(members["t/a"], "a");
        assert_eq!(members["t/*.txt"], "./");
        assert_eq!(members["t/doc/"], "doc/");
    }

    #[test]
    fn wrong_types_degrade_to_absent_rather_than_failing_to_parse() {
        let d = dep(r#"{"repository": 42, "files": {"LICENSE": 42}}"#);
        assert!(d.repository.is_none());
        assert!(d.files.is_none());
    }

    #[test]
    fn locked_and_hash_version_file_follow_javascript_truthiness() {
        for locked in [r#""yes""#, r#""true""#, "1", "[]"] {
            let d = dep(&format!(r#"{{"locked": {locked}}}"#));
            assert_eq!(d.locked, Some(true), "{locked}");
        }
        for unlocked in [r#""""#, "0", "false"] {
            let d = dep(&format!(r#"{{"locked": {unlocked}}}"#));
            assert_eq!(d.locked, Some(false), "{unlocked}");
        }
        let hashed =
            |value: &str| dep(&format!(r#"{{"hashVersionFile": {value}}}"#)).hash_version_file;
        assert_eq!(hashed("1"), Some(HashVersionFile::Flag(true)));
        assert_eq!(hashed(r#""""#), Some(HashVersionFile::Flag(false)));
        assert_eq!(
            hashed(r#""a.txt""#),
            Some(HashVersionFile::Path("a.txt".to_owned()))
        );
    }

    #[test]
    fn bin_takes_one_path_or_a_list_and_refuses_anything_else() {
        let parse = |bin: &str| {
            serde_json::from_str::<RawDependency>(&format!(r#"{{"bin":{bin}}}"#)).map(|d| d.bin)
        };
        assert_eq!(parse(r#""a/go""#).unwrap(), Some(vec!["a/go".to_owned()]));
        assert_eq!(
            parse(r#"["a/go","a/gofmt"]"#).unwrap(),
            Some(vec!["a/go".to_owned(), "a/gofmt".to_owned()])
        );
        assert!(parse("true").is_err());
    }

    #[test]
    fn a_file_listed_twice_is_refused_unless_both_are_member_maps() {
        let files = |files: &str| {
            dep(&format!(
                r#"{{"repository": "https://github.com/a/b", "files": {files}}}"#
            ))
            .validate("x")
        };
        for repeated in [
            r#"["LICENSE", {"LICENSE": "COPYING"}]"#,
            r#"[{"{release}/a.zip": ["x"]}, {"{release}/a.zip": {"y": "z"}}]"#,
        ] {
            let error = files(repeated).unwrap_err().to_string();
            assert!(error.contains("appears more than once"), "{error}");
        }
        files(r#"[{"{release}/a.zip": {"x": "x"}}, {"{release}/a.zip": {"y": "z"}}]"#).unwrap();
    }

    #[test]
    fn validate_reports_invalid_keys() {
        let d = dep(r#"{"files": ["a"]}"#);
        assert_eq!(
            d.validate("Foo").unwrap_err().to_string(),
            "config key 'vendorDependencies.Foo.repository' is not a valid github url"
        );

        let d = dep(r#"{"repository": "https://github.com/a/b", "files": []}"#);
        assert_eq!(
            d.validate("Foo").unwrap_err().to_string(),
            "config key 'vendorDependencies.Foo.files' is not a valid file path, mapping, or array"
        );

        let d =
            dep(r#"{"repository": "https://github.com/a/b", "files": ["x"], "releaseRegex": "("}"#);
        assert_eq!(
            d.validate("Foo").unwrap_err().to_string(),
            "config key 'vendorDependencies.Foo.releaseRegex' must be a valid regex string"
        );
    }

    fn err(json: &str) -> String {
        dep(json).validate("Foo").unwrap_err().to_string()
    }

    #[test]
    fn url_mode_validates_its_own_keys() {
        assert_eq!(
            err(
                r#"{"repository":"https://github.com/a/b","url":"https://x.io","files":[{"{url}":"a"}]}"#
            ),
            "vendorDependencies.Foo sets both 'repository' and 'url'; keep one"
        );
        assert_eq!(
            err(r#"{"url":"x.io","files":[{"{url}":"a"}]}"#),
            "config key 'vendorDependencies.Foo.url' is not a valid http(s) url"
        );
        assert_eq!(
            err(r#"{"url":"https://x.io","latest":"x","files":[{"{url}":"a"}]}"#),
            "config key 'vendorDependencies.Foo.latest' does not name a valid http(s) url"
        );
        assert_eq!(
            err(r#"{"url":"https://x.io","latest":{"regex":"("},"files":[{"{url}":"a"}]}"#),
            "config key 'vendorDependencies.Foo.latest.regex' must be a valid regex string"
        );
        assert_eq!(
            err(
                r#"{"url":"https://x.io","latest":{"url":"https://x.io/v","selector":"h2["},"files":[{"{url}":"a"}]}"#
            ),
            "config key 'vendorDependencies.Foo.latest.selector' must be a valid CSS selector, optionally ending in ::attr(name)"
        );
        assert_eq!(
            err(
                r#"{"url":"https://x.io","latest":{"url":"https://x.io/r.git","selector":"h2"},"files":[{"{url}":"a"}]}"#
            ),
            "config key 'vendorDependencies.Foo.latest.selector' needs a 'latest.url' that isn't a .git URL"
        );
        assert_eq!(
            err(r#"{"url":"https://x.io","latest":{"selector":"h2"},"files":[{"{url}":"a"}]}"#),
            "config key 'vendorDependencies.Foo.latest.selector' needs a 'latest.url' that isn't a .git URL"
        );
        assert_eq!(
            err(
                r#"{"url":"https://x.io","latest":{"url":"https://x.io/r.git","json":"/v"},"files":[{"{url}":"a"}]}"#
            ),
            "config key 'vendorDependencies.Foo.latest.json' needs a 'latest.url' that isn't a .git URL"
        );
        assert_eq!(
            err(
                r#"{"url":"https://x.io","latest":{"url":"https://x.io/v","selector":"h2","json":"/v"},"files":[{"{url}":"a"}]}"#
            ),
            "config keys 'vendorDependencies.Foo.latest.selector' and 'latest.json' can't both be set; keep one"
        );
        assert_eq!(
            err(r#"{"url":"https://x.io","latest":{"regex":"v(.+)"},"files":[{"{url}":"a"}]}"#),
            "config key 'vendorDependencies.Foo.latest.regex' needs a 'latest.url' to read"
        );
        assert_eq!(
            err(
                r#"{"url":"https://x.io/v{version}","version":"1.0.0","latest":"{url}","files":[{"{url}":"a"}]}"#
            ),
            "config key 'vendorDependencies.Foo.latest' can't hold {version} or {tag}, since it is what finds the version"
        );
        assert_eq!(
            err(r#"{"url":"https://x.io","hashVersionFile":true,"files":[{"{url}":"a"}]}"#),
            "config key 'vendorDependencies.Foo.hashVersionFile' only applies to a 'repository' dependency"
        );
        assert_eq!(
            err(r#"{"url":"https://x.io","files":["{url}/a.js"]}"#),
            r#"'{url}/a.js' in vendorDependencies.Foo.files needs an output name, like { "{url}/a.js": "file" }"#
        );
        assert_eq!(
            err(r#"{"url":"https://x.io","files":[{"{release}/a.zip":"a"}]}"#),
            "'{release}/a.zip' in vendorDependencies.Foo.files is not a URL"
        );
        assert_eq!(
            err(r#"{"url":"https://x.io/v{version}","files":[{"{url}":"a"}]}"#),
            "vendorDependencies.Foo uses {version} or {tag} but sets neither 'version' nor 'latest'"
        );
    }

    #[test]
    fn an_installer_runs_exactly_one_file_and_its_key_is_checked() {
        let base = r#""repository":"https://github.com/a/b","install":"installer""#;
        dep(&format!(r#"{{{base},"files":"{{release}}/setup.exe"}}"#))
            .validate("Foo")
            .unwrap();
        dep(r#"{"repository":"https://github.com/a/b","files":"setup.exe","install":true}"#)
            .validate("Foo")
            .unwrap();
        // One member out of an archive is one file too.
        dep(&format!(
            r#"{{{base},"files":{{"{{release}}/a.zip":["setup.exe"]}}}}"#
        ))
        .validate("Foo")
        .unwrap();
        assert_eq!(
            err(&format!(r#"{{{base},"files":["a.exe","b.exe"]}}"#)),
            "vendorDependencies.Foo runs an installer, so its files must name exactly one file to run (they name 2)"
        );
        assert_eq!(
            err(&format!(
                r#"{{{base},"files":{{"{{release}}/a.zip":{{"*.exe":"./"}}}}}}"#
            )),
            "vendorDependencies.Foo runs an installer, so its files must name the one file to run, not the folder or pattern '*.exe'"
        );
        assert_eq!(
            err(r#"{"repository":"https://github.com/a/b","files":"a","install":{"silent":true}}"#),
            "config key 'vendorDependencies.Foo.install' must be true, false, 'installer', 'font', 'package', an installer type (nsis, inno, msi, msix, exe), or { type, args, scope, relaunch }"
        );
        assert_eq!(
            err(r#"{"repository":"https://github.com/a/b","files":"a","install":1}"#),
            "config key 'vendorDependencies.Foo.install' must be true, false, 'installer', 'font', 'package', an installer type (nsis, inno, msi, msix, exe), or { type, args, scope, relaunch }"
        );
    }

    #[test]
    fn a_named_group_no_url_uses_needs_no_values() {
        // A config written before values existed may name its version group.
        let entry = dep(
            r#"{"url":"https://x.io/v{version}","latest":{"url":"https://x.io/v","regex":"v(?<ver>[0-9.]+)"},"files":[{"{url}":"a"}]}"#,
        );
        entry.validate("Foo").unwrap();
        let super::Source::Url(source) = entry.resolve("Foo").unwrap().source else {
            panic!("a url dependency");
        };
        assert_eq!(source.wanted.as_deref(), Some(&[][..]));
        assert!(!source.finds_values());

        assert_eq!(
            err(
                r#"{"url":"https://x.io/{tag}","latest":{"url":"https://x.io/v","regex":"(?<tag>v1)"},"files":[{"{url}":"a"}]}"#
            ),
            "config key 'vendorDependencies.Foo.latest.regex' names a group 'tag', which is a placeholder vendor fills itself"
        );
    }

    #[test]
    fn find_lookups_are_checked_and_written_back() {
        let with_find = |find: &str, latest_url: &str| {
            format!(
                r#"{{"url":"https://x.io/{{file}}","latest":{{"url":"{latest_url}","find":{find}}},"files":[{{"{{url}}":"a"}}]}}"#
            )
        };
        let page = "https://x.io/v.json";
        dep(&with_find(r#"{"file":{"json":"/file"}}"#, page))
            .validate("Foo")
            .unwrap();
        let cases = [
            (
                r#"{"my-file":{"json":"/f"}}"#,
                page,
                "'vendorDependencies.Foo.latest.find.my-file' is not a placeholder name. Use letters, digits and _",
            ),
            (
                r#"{"tag":{"json":"/f"}}"#,
                page,
                "'vendorDependencies.Foo.latest.find.tag' is a placeholder vendor fills itself",
            ),
            (
                r#"{"file":{"regex":"("}}"#,
                page,
                "'vendorDependencies.Foo.latest.find.file' has a regex that is not valid",
            ),
            (
                r#"{"file":{"selector":"a","json":"/f"}}"#,
                page,
                "'vendorDependencies.Foo.latest.find.file' sets both selector and json; keep one",
            ),
            (
                r#"{"file":{"json":"/f"}}"#,
                "https://x.io/r.git",
                "'vendorDependencies.Foo.latest.find.file' needs a url, because 'latest' reads no page it could search",
            ),
            (
                r#"{"file":{"url":"ftp://x.io","json":"/f"}}"#,
                page,
                "'vendorDependencies.Foo.latest.find.file' has a url that is not http(s) and does not start with {url}",
            ),
        ];
        for (find, latest_url, message) in cases {
            assert_eq!(
                err(&with_find(find, latest_url)),
                format!("config key {message}")
            );
        }

        // An entry with `find` writes back as the object form, with `find` kept.
        let entry = dep(&with_find(r#"{"file":{"json":"/file"}}"#, page));
        let written = entry.config_value().unwrap();
        assert_eq!(written["latest"]["find"]["file"]["json"], "/file");
        assert_eq!(written["latest"]["url"], page);
    }

    #[test]
    fn a_font_dependency_lands_in_the_user_font_folder() {
        let fonts =
            dep(r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":"font"}"#);
        fonts.validate("Foo").unwrap();
        assert_eq!(fonts.folder_key(), Some(crate::fonts::FONT_FOLDER));
        assert!(fonts.resolve("Foo").unwrap().fonts);
        let config = crate::model::VendorConfig::default();
        assert_eq!(
            crate::config::dependency_folder(
                &config,
                std::path::Path::new("/p/vendor.json"),
                fonts.folder_key(),
                "Foo"
            ),
            crate::fonts::user_folder().join("Foo")
        );
        assert_eq!(
            err(
                r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":"font","bin":["a.ttf"]}"#
            ),
            "vendorDependencies.Foo.bin: 'a.ttf' has nothing to link, because fonts are not commands"
        );
    }

    #[test]
    fn github_mode_refuses_url_only_keys() {
        assert_eq!(
            err(r#"{"repository":"https://github.com/a/b","latest":"https://x.io","files":["a"]}"#),
            "config key 'vendorDependencies.Foo.latest' only applies to a 'url' dependency"
        );
        assert_eq!(
            err(
                r#"{"repository":"https://github.com/a/b","latest":{"selector":"h2"},"files":["a"]}"#
            ),
            "config key 'vendorDependencies.Foo.latest' only applies to a 'url' dependency"
        );
        assert_eq!(
            err(r#"{"repository":"https://github.com/a/b","latest":{"json":"/v"},"files":["a"]}"#),
            "config key 'vendorDependencies.Foo.latest' only applies to a 'url' dependency"
        );
    }

    #[test]
    fn valid_url_dependencies_pass() {
        for ok in [
            r#"{"url":"https://x.io/v{version}","latest":"https://x.io/latest","files":[{"{url}":"tool.exe"}]}"#,
            r#"{"url":"https://x.io/v{tag}","version":"v1.0.0","files":[{"{url}/a.zip":["a"]}]}"#,
            r#"{"url":"https://x.io","files":[{"https://cdn.x.io/b.js":"b.js","{url}/c.zip":{"c":"d"}}]}"#,
            r#"{"url":"https://x.io/tool.exe","files":{"{url}":"tool.exe"}}"#,
            r#"{"url":"https://x.io/a.user.js","latest":{"url":"{url}","regex":"@version +([0-9.]+)"},"files":{"{url}":"a.js"}}"#,
            r##"{"url":"https://x.io/v{tag}","latest":{"url":"https://x.io/changes","selector":"#latest"},"files":[{"{url}":"t"}]}"##,
            r#"{"url":"https://x.io/{version}","latest":{"url":"https://x.io/index.json","json":"versions"},"files":[{"{url}":"t"}]}"#,
            r#"{"url":"https://x.io/{version}","latest":{"url":"https://x.io/list.json","json":""},"files":[{"{url}":"t"}]}"#,
        ] {
            dep(ok).validate("Foo").unwrap();
        }
    }

    #[test]
    fn short_url_files_mean_the_url_download() {
        for (short, full) in [
            (r#""tool.exe""#, r#"[{"{url}":"tool.exe"}]"#),
            (r#"["tool.exe"]"#, r#"[{"{url}":"tool.exe"}]"#),
            (
                r#"{"bin/a.dll":"a.dll"}"#,
                r#"[{"{url}":{"bin/a.dll":"a.dll"}}]"#,
            ),
        ] {
            let url = r#""url":"https://x.io/v{version}","version":"1.0.0""#;
            let short = dep(&format!(r#"{{{url},"files":{short}}}"#));
            let full = dep(&format!(r#"{{{url},"files":{full}}}"#));
            short.validate("Foo").unwrap();
            assert_eq!(
                short.resolve("Foo").unwrap().files,
                full.resolve("Foo").unwrap().files
            );

            let mut loaded = short.clone();
            loaded.apply_defaults(&super::DefaultOptions::default());
            assert_eq!(loaded.files, full.files, "{short:?}");
        }
    }

    #[test]
    fn short_url_files_refuse_what_they_cannot_mean() {
        let err = |files: &str| {
            dep(&format!(r#"{{"url":"https://x.io","files":{files}}}"#))
                .validate("Foo")
                .unwrap_err()
                .to_string()
        };
        let short = "vendorDependencies.Foo.files names no URL";
        assert!(err(r#"["a","b"]"#).starts_with(short));
        assert!(err(r#"{"a.zip":["a"]}"#).starts_with(short));
        assert_eq!(
            err(r#"["a",{"{url}":"b"}]"#),
            "'a' in vendorDependencies.Foo.files is not a URL"
        );
    }

    #[test]
    fn url_files_are_written_short_when_they_read_back_the_same() {
        let written = |files: &str, url: Option<&str>| {
            let files: Vec<FileEntry> = serde_json::from_str(files).unwrap();
            super::files_config_value(&files, url).to_string()
        };
        let url = Some("https://x.io");
        assert_eq!(written(r#"[{"{url}":"a"}]"#, url), r#""a""#);
        assert_eq!(written(r#"[{"{url}":{"m":"a"}}]"#, url), r#"{"m":"a"}"#);
        for full in [
            r#"[{"{url}":["m"]}]"#,
            r#"[{"{url}/a.js":"a"}]"#,
            r#"[{"{url}":"a","https://cdn.x.io/b":"b"}]"#,
            r#"[{"{url}":{"https://y.io/m":"a"}}]"#,
        ] {
            assert_eq!(written(full, url), full);
        }
        assert_eq!(written(r#"[{"{url}":"a"}]"#, None), r#"[{"{url}":"a"}]"#);

        let entry = dep(r#"{"url":"https://x.io","files":[{"{url}":"a"}]}"#);
        assert_eq!(entry.config_value().unwrap()["files"], "a");
    }

    #[test]
    fn an_empty_version_regex_is_unset() {
        let d = dep(r#"{"url":"https://x.io","latest":{"regex":""},"files":[{"{url}":"a"}]}"#);
        let super::Source::Url(source) = d.resolve("tool").unwrap().source else {
            panic!("a url dependency")
        };
        assert_eq!(source.version_regex, None);
    }

    #[test]
    fn defaults_fill_only_the_matching_mode() {
        let defaults: super::DefaultOptions = serde_json::from_str(
            r#"{"repository":"https://github.com/a/b","releaseRegex":"^v","hashVersionFile":true,"latest":"https://x.io/v"}"#,
        )
        .unwrap();
        let mut url_dep = dep(r#"{"url":"https://x.io","files":[{"{url}":"a"}]}"#);
        url_dep.apply_defaults(&defaults);
        assert!(
            url_dep.repository.is_none()
                && url_dep.release_regex.is_none()
                && url_dep.hash_version_file.is_none()
        );
        assert_eq!(
            url_dep
                .latest
                .as_ref()
                .and_then(|latest| latest.url.as_deref()),
            Some("https://x.io/v")
        );
        url_dep.validate("Foo").unwrap();

        let mut gh_dep = dep(r#"{"files":["a"]}"#);
        gh_dep.apply_defaults(&defaults);
        assert!(gh_dep.latest.is_none());
        assert_eq!(gh_dep.repository.as_deref(), Some("https://github.com/a/b"));
    }

    #[test]
    fn default_latest_fills_key_by_key() {
        let defaults: super::DefaultOptions =
            serde_json::from_str(r#"{"latest":{"regex":"v(.+)","selector":"h2"}}"#).unwrap();

        let mut d = dep(
            r#"{"url":"https://x.io/{version}","latest":"https://x.io/changes","files":[{"{url}":"a"}]}"#,
        );
        d.apply_defaults(&defaults);
        let latest = d.latest.clone().unwrap();
        assert_eq!(latest.url.as_deref(), Some("https://x.io/changes"));
        assert_eq!(latest.regex.as_deref(), Some("v(.+)"));
        assert_eq!(latest.selector.as_deref(), Some("h2"));
        d.validate("Foo").unwrap();

        d.strip_defaults(&defaults);
        assert_eq!(
            d.latest,
            Some(super::Latest {
                url: Some("https://x.io/changes".into()),
                ..super::Latest::default()
            })
        );

        let mut d = dep(
            r#"{"url":"https://x.io/{version}","latest":{"url":"https://x.io/v.json","json":"/v"},"files":[{"{url}":"a"}]}"#,
        );
        d.apply_defaults(&defaults);
        let latest = d.latest.clone().unwrap();
        assert_eq!(latest.selector, None);
        assert_eq!(latest.json.as_deref(), Some("/v"));
        d.validate("Foo").unwrap();
    }

    #[test]
    fn default_find_adds_the_lookups_a_dependency_lacks() {
        let defaults: super::DefaultOptions = serde_json::from_str(
            r#"{"latest":{"find":{"file":{"json":"/a"},"sum":{"json":"/s"}}}}"#,
        )
        .unwrap();
        let mut d = dep(
            r#"{"url":"https://x.io/{file}","latest":{"url":"https://x.io/v.json","find":{"file":{"json":"/b"}}},"files":[{"{url}":"a"}]}"#,
        );
        d.apply_defaults(&defaults);
        let find = &d.latest.as_ref().unwrap().find;
        assert_eq!(find["file"].json.as_deref(), Some("/b"));
        assert_eq!(find["sum"].json.as_deref(), Some("/s"));

        d.strip_defaults(&defaults);
        let find = &d.latest.as_ref().unwrap().find;
        assert_eq!(find.keys().collect::<Vec<_>>(), ["file"]);
    }

    #[test]
    fn default_vendor_folder_skips_fonts() {
        let defaults: super::DefaultOptions =
            serde_json::from_str(r#"{"vendorFolder":"./third_party"}"#).unwrap();
        let mut d =
            dep(r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":"font"}"#);
        d.apply_defaults(&defaults);
        assert_eq!(d.vendor_folder, None);
        assert_eq!(d.folder_key(), Some(crate::fonts::FONT_FOLDER));
        d.validate("Foo").unwrap();

        let mut d = dep(
            r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":"font","vendorFolder":"./third_party"}"#,
        );
        d.strip_defaults(&defaults);
        assert_eq!(d.vendor_folder.as_deref(), Some("./third_party"));
    }

    #[test]
    fn default_install_fills_and_false_opts_out() {
        let fonts: super::DefaultOptions =
            serde_json::from_str(r#"{"install":"font","vendorFolder":"./third_party"}"#).unwrap();
        let mut d = dep(r#"{"repository":"https://github.com/a/b","files":["a.ttf"]}"#);
        d.apply_defaults(&fonts);
        assert!(d.installs_fonts());
        assert_eq!(d.vendor_folder, None);
        d.validate("Foo").unwrap();
        d.strip_defaults(&fonts);
        assert_eq!(d.install, None);

        let mut d =
            dep(r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":false}"#);
        d.apply_defaults(&fonts);
        assert!(!d.installs_fonts());
        assert_eq!(d.vendor_folder.as_deref(), Some("./third_party"));
        d.strip_defaults(&fonts);
        assert_eq!(d.install, Some(serde_json::json!(false)));

        // Without a default, `false` says nothing and isn't written.
        d.strip_defaults(&super::DefaultOptions::default());
        assert_eq!(d.install, None);
    }

    #[test]
    fn hash_version_target_resolves_true_to_the_first_file() {
        let d = dep(
            r#"{"repository":"https://github.com/a/b","files":["dist/x.js","y"],"hashVersionFile":true}"#,
        );
        let resolved = d.resolve("b").unwrap();
        assert_eq!(
            resolved.hash_version_target().unwrap().as_deref(),
            Some("dist/x.js")
        );

        let d = dep(
            r#"{"repository":"https://github.com/a/b","files":[{"k":"v"}],"hashVersionFile":true}"#,
        );
        let resolved = d.resolve("b").unwrap();
        assert_eq!(
            resolved.hash_version_target().unwrap().as_deref(),
            Some("k")
        );
    }

    #[test]
    fn hash_version_flag_false_means_track_releases() {
        let d =
            dep(r#"{"repository":"https://github.com/a/b","files":["x"],"hashVersionFile":false}"#);
        assert_eq!(d.hash_version_file, Some(HashVersionFile::Flag(false)));
        assert!(
            d.resolve("b")
                .unwrap()
                .hash_version_target()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn defaults_only_fill_absent_fields() {
        let mut d = dep(r#"{"version": "v1"}"#);
        let defaults: super::DefaultOptions = serde_json::from_str(
            r#"{"repository": "https://github.com/a/b", "version": "v9", "hashVersionFile": true}"#,
        )
        .unwrap();
        d.apply_defaults(&defaults);
        assert_eq!(d.version.as_deref(), Some("v1"));
        assert_eq!(d.repository.as_deref(), Some("https://github.com/a/b"));
        assert_eq!(d.hash_version_file, Some(HashVersionFile::Flag(true)));
    }

    fn validated(json: &str) -> crate::error::Result<()> {
        dep(json).validate("d")
    }

    #[test]
    fn folders_and_patterns_are_valid_files() {
        validated(r#"{"repository": "https://github.com/a/b", "files": ["docs/*.md", "fonts/"]}"#)
            .unwrap();
        validated(r#"{"repository": "https://github.com/a/b", "files": {"*.md": "docs/"}}"#)
            .unwrap();
    }

    #[test]
    fn malformed_selections_are_refused() {
        for json in [
            r#"{"repository": "https://github.com/a/b", "files": ["a/[b*"]}"#,
            r#"{"repository": "https://github.com/a/b", "files": [{"a/": ["x"]}]}"#,
            r#"{"repository": "https://github.com/a/b", "files": [{"a/*": {"x": "y"}}]}"#,
            r#"{"repository": "https://github.com/a/b", "files": [{"{release}/a.zip": {"x/*": {"x/a": "a"}}}]}"#,
            r#"{"url": "https://x.io/a.zip", "files": {"bin/[*": "bin/"}}"#,
        ] {
            assert!(validated(json).is_err(), "{json}");
        }
    }

    #[test]
    fn a_folder_inside_a_release_is_refused() {
        assert!(
            validated(r#"{"repository": "https://github.com/a/b", "files": ["{release}/dist/"]}"#)
                .is_err()
        );
    }

    #[test]
    fn a_release_asset_pattern_needs_a_name_and_a_valid_glob() {
        let repo = r#""repository": "https://github.com/a/b""#;
        let unnamed = validated(&format!(
            r#"{{{repo}, "files": ["{{release}}/tool-*.exe"]}}"#
        ));
        assert_eq!(
            unnamed.unwrap_err().to_string(),
            "'{release}/tool-*.exe' in vendorDependencies.d is a release asset pattern, so it needs a name to save the asset as"
        );
        assert!(
            validated(&format!(
                r#"{{{repo}, "files": {{"{{release}}/tool-[*.exe": "tool.exe"}}}}"#
            ))
            .is_err()
        );
        for files in [
            r#"{"{release}/tool-*-x64.exe": "tool.exe"}"#,
            r#"{"{release}/tool-{version}-*.zip": ["bin/tool"]}"#,
        ] {
            validated(&format!(r#"{{{repo}, "files": {files}}}"#)).unwrap();
        }
    }

    #[test]
    fn hash_version_file_true_needs_a_single_first_file() {
        for json in [
            r#"{"repository": "https://github.com/a/b", "files": ["fonts/"], "hashVersionFile": true}"#,
            r#"{"repository": "https://github.com/a/b", "files": ["*.md"], "hashVersionFile": true}"#,
        ] {
            assert!(validated(json).is_err(), "{json}");
        }
        validated(
            r#"{"repository": "https://github.com/a/b", "files": ["*.md"], "hashVersionFile": "README.md"}"#,
        )
        .unwrap();
    }
}
