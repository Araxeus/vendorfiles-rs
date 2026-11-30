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

/// What one file spec writes into the dependency folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOutput {
    /// The downloaded file itself, saved at this path.
    File(String),
    /// Archive members, as member→output pairs.
    Members(Vec<(String, String)>),
}

impl FileTarget {
    /// What this target writes.
    #[must_use]
    pub fn output(&self) -> FileOutput {
        match self {
            Self::Rename(output) => FileOutput::File(output.clone()),
            Self::ExtractList(list) => {
                FileOutput::Members(list.iter().map(|e| (e.clone(), e.clone())).collect())
            }
            Self::ExtractMap(map) => {
                FileOutput::Members(map.iter().map(|(i, o)| (i.clone(), o.clone())).collect())
            }
            Self::Selected(declared) => FileOutput::Members(
                declared
                    .values()
                    .flat_map(|matched| matched.iter().map(|(i, o)| (i.clone(), o.clone())))
                    .collect(),
            ),
        }
    }

    /// The archive members this target selects, as input→output pairs.
    ///
    /// Returns `None` for [`FileTarget::Rename`], which is not an extraction.
    #[must_use]
    pub fn extraction_pairs(&self) -> Option<Vec<(String, String)>> {
        match self.output() {
            FileOutput::File(_) => None,
            FileOutput::Members(pairs) => Some(pairs),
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

/// Where one file spec downloads from.
#[derive(Debug, Clone, Copy)]
pub enum Fetch<'a> {
    /// A file in the repository tree.
    RepoFile(&'a Repository),
    /// A folder or pattern in the repository tree.
    RepoSelection(&'a Repository),
    /// An asset of the release.
    ReleaseAsset(&'a Repository),
    /// A file at a `url`.
    Url(&'a UrlSource),
}

impl<'a> Fetch<'a> {
    /// Classifies `input` for a dependency downloading from `source`.
    #[must_use]
    pub fn of(source: &'a Source, input: &str) -> Self {
        match source {
            Source::Url(url) => Self::Url(url),
            Source::GitHub(repo) if is_selection(input) => Self::RepoSelection(repo),
            Source::GitHub(repo) if is_release_path(input) => Self::ReleaseAsset(repo),
            Source::GitHub(repo) => Self::RepoFile(repo),
        }
    }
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
    fn validate_bin(&self, name: &str, placement: &Placement) -> Result<()> {
        let bin = placement.bin();
        if bin.is_empty() {
            return Ok(());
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
        let placement = self.placement(name)?;
        self.validate_bin(name, &placement)?;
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

        let placement = self.placement(&name)?;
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
