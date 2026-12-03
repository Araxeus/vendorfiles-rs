//! A dependency's `files`: entries, targets, and the flattened specs an install works from.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::{Repository, Source};
use crate::error::Result;
use crate::selection::{asset_matcher, is_asset_pattern, is_member_selection, is_selection};
use crate::template::{
    basename, expand_url, is_http_url, is_release_path, replace_version, strip_release_prefix,
    uses_version,
};
use crate::url_source::UrlSource;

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
pub(super) fn entry_inputs(entry: &FileEntry) -> Box<dyn Iterator<Item = &str> + '_> {
    match entry {
        FileEntry::Simple(input) => Box::new(std::iter::once(input.as_str())),
        FileEntry::Mapped(map) => Box::new(map.keys().map(String::as_str)),
    }
}

/// The first input `files` lists twice, unless both times as a map of archive members.
///
/// Member maps of one archive are joined into one extraction. Any other repeat would download a
/// file the lockfile never records, since the lock keeps one target per input.
pub(super) fn repeated_input(files: &[FileEntry]) -> Option<&str> {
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
pub(super) fn asset_pattern_problem(entry: &FileEntry) -> Option<(&str, String)> {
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
pub(super) fn is_url_input(input: &str, url: &str) -> bool {
    is_http_url(&expand_url(input, url))
}

/// A file-like last URL path segment. Keep templates until the version is known.
fn url_filename<'a>(input: &'a str, url: &str) -> Option<&'a str> {
    if !is_url_input(input, url) {
        return None;
    }
    let path = input.split(['?', '#']).next()?;
    let (parent, name) = path.rsplit_once('/')?;
    // A host alone, a trailing slash, or a download endpoint needs an explicit name.
    if parent.ends_with(':') || parent.ends_with(":/") {
        return None;
    }
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty()
        && !ext.is_empty()
        && ext.bytes().all(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_.{} ".contains(c)))
    .then_some(name)
}

/// Expands a `url` dependency's short `files` into the full form, keyed by `{url}`.
///
/// The short form names no URL and describes the `{url}` download alone. A string is the name it
/// saves under, and a map takes archive members to names. Returns `None` for any other `files`.
#[must_use]
pub fn expand_url_files(files: &[FileEntry], url: &str) -> Option<Vec<FileEntry>> {
    if files
        .iter()
        .any(|entry| matches!(entry, FileEntry::Simple(input) if is_url_input(input, url)))
    {
        return files
            .iter()
            .map(|entry| match entry {
                FileEntry::Simple(input) => Some(FileEntry::Mapped(IndexMap::from([(
                    input.clone(),
                    FileTarget::Rename(url_filename(input, url)?.to_owned()),
                )]))),
                mapped @ FileEntry::Mapped(_) => Some(mapped.clone()),
            })
            .collect();
    }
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
    if map.len() == 1
        && let Some((input, FileTarget::Rename(output))) = map.first()
        && url_filename(input, url) == Some(output.as_str())
    {
        return serde_json::Value::String(input.clone());
    }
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
pub(super) fn target_uses_version(target: &FileTarget) -> bool {
    match target {
        FileTarget::Rename(output) => uses_version(output),
        FileTarget::ExtractList(members) => members.iter().any(|m| uses_version(m)),
        FileTarget::ExtractMap(members) => members
            .iter()
            .any(|(member, output)| uses_version(member) || uses_version(output)),
        FileTarget::Selected(declared) => declared.keys().any(|m| uses_version(m)),
    }
}
