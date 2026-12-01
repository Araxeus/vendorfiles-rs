//! `vendor-lock.json` - the record of what was actually written into a dependency folder.
//!
//! Field order (`repository` or `url`, `version`, `files`) and key order inside `files` are part of the
//! on-disk format, so every map here is an [`IndexMap`].

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::error::{Result, VendorError};
use crate::fsx::{self, anchor};
use crate::model::{FileEntry, FileTarget, Placed};
use crate::selection::{Matched, Member, Selections, is_member_selection, is_selection};
use crate::template::replace_version;

/// The `files` map of a single locked dependency: config input → what landed on disk.
///
/// A folder or pattern key maps each source file it matched to its output, in the shape of an
/// archive's member map.
pub type LockFiles = IndexMap<String, FileTarget>;

/// How many `..` a recorded `savePath` may climb before it is written as an absolute path.
const MAX_PARENT_HOPS: usize = 2;

/// The lockfile's file name.
pub const LOCKFILE_NAME: &str = "vendor-lock.json";

/// One dependency's entry in the lockfile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct VendorLock {
    /// The GitHub repository, for a dependency that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// The `url`, for a dependency that downloads from one instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub version: String,
    pub files: LockFiles,
    /// The git blob of each repository file a folder or pattern selected, by source path. An
    /// update reuses a file whose blob and output have not changed.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub blobs: IndexMap<String, String>,
    /// The links `bin` wrote at the top of the dependency folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bin: Vec<String>,
    /// What an installer put on the machine, for an `installer` dependency. Its `files` are then
    /// empty, since nothing is kept in the dependency folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<crate::installer::Installed>,
    /// Where the dependency was installed, recorded only with `singleLockfile` (otherwise the
    /// lockfile's own folder is the dependency folder). Relative to the lockfile's folder when
    /// close to it or inside the project, absolute otherwise.
    #[serde(rename = "savePath", default, skip_serializing_if = "Option::is_none")]
    pub save_path: Option<String>,
    /// The config that installed this entry, recorded only for a lockfile outside that config's
    /// folder, where other configs may keep entries too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
    /// An install of this entry started and has not finished. Its `files` then list everything
    /// that install may have written, so the next one can clear it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// The values `latest` found with this version. A `url` dependency's URLs use them.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub values: IndexMap<String, String>,
    /// The menu shortcuts written, by file name in the user's menu folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shortcuts: Vec<String>,
    /// Relative targets of the menu shortcuts, in the same order as their filenames.
    #[serde(
        default,
        rename = "shortcutTargets",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub shortcut_targets: Vec<String>,
}

/// The `savePath` to record for `folder`, given the folder holding the lockfile.
///
/// Relative (with `/` separators) when `folder` is inside `lock_dir`, at most
/// `MAX_PARENT_HOPS` levels above-and-beside it, or anywhere inside the project - a path that
/// belongs to the checkout must not turn machine-specific just because the lockfile sits deep.
/// Absolute otherwise. All paths must already be normalised.
#[must_use]
pub fn save_path(lock_dir: &Path, project_dir: &Path, folder: &Path) -> String {
    let from: Vec<_> = lock_dir.components().collect();
    let to: Vec<_> = folder.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let hops = from.len() - common;
    // No shared root (another drive) can only be spelled absolutely.
    if common == 0 || (hops > MAX_PARENT_HOPS && !folder.starts_with(project_dir)) {
        return folder.display().to_string();
    }
    let parts: Vec<_> = std::iter::repeat_n("..".to_owned(), hops)
        .chain(
            to[common..]
                .iter()
                .map(|c| c.as_os_str().to_string_lossy().into_owned()),
        )
        .collect();
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// The folder an entry was installed to, if it recorded one.
#[must_use]
pub fn saved_folder(lock_dir: &Path, lock: &VendorLock) -> Option<PathBuf> {
    lock.save_path
        .as_deref()
        .map(|saved| anchor(lock_dir, saved))
}

/// The folder an entry's files may be deleted from, or `None` when the lockfile cannot vouch for
/// any.
///
/// A lockfile is data anyone can commit, so the folder it records (`savePath`) counts only when
/// the config vouches for it: it is the dependency's current `folder`, it lies inside `project`,
/// the config's folder, or the config is `trusted`. Outputs are then confined to this folder.
#[must_use]
pub fn delete_root(
    lock_dir: &Path,
    lock: &VendorLock,
    folder: &Path,
    project: &Path,
    trusted: bool,
) -> Option<PathBuf> {
    match saved_folder(lock_dir, lock) {
        None => Some(folder.to_path_buf()),
        Some(saved) if trusted || saved == folder || saved.starts_with(project) => Some(saved),
        Some(_) => None,
    }
}

/// The whole lockfile: dependency name → lock entry.
pub type Lockfile = IndexMap<String, VendorLock>;

/// Substitutes `{version}` in every string *value* of a target.
///
/// Keys are deliberately left alone: the reference's `replaceVersionInObject` only rewrites
/// values, which is why archive names keep their `{version}` placeholder in the lockfile.
fn replace_version_in_target(target: &FileTarget, version: &str) -> FileTarget {
    match target {
        FileTarget::Rename(s) => FileTarget::Rename(replace_version(s, version)),
        FileTarget::ExtractList(list) => {
            FileTarget::ExtractList(list.iter().map(|s| replace_version(s, version)).collect())
        }
        FileTarget::ExtractMap(map) => FileTarget::ExtractMap(
            map.iter()
                .map(|(k, v)| (k.clone(), replace_version(v, version)))
                .collect(),
        ),
        FileTarget::Selected(_) => target.clone(),
    }
}

/// Projects a config `files` array into the lockfile's `files` map.
///
/// Later entries overwrite earlier ones by key while keeping the earlier key's position -
/// the semantics of repeated `Object.assign` in the reference.
///
/// Folders and patterns are left out, since their outputs depend on what the repository holds.
/// See [`expanded_lock`].
#[must_use]
pub fn config_files_to_lock_files(files: &[FileEntry], version: &str) -> LockFiles {
    crate::model::flatten_files(files)
        .into_iter()
        .filter(|spec| !is_selection(&spec.input))
        .map(|spec| (spec.input, replace_version_in_target(&spec.output, version)))
        .collect()
}

/// Every file a config `files` array names outright, relative to the dependency folder.
///
/// Folders and patterns are left out, archive members included, since their files are known only
/// once they are matched. Their destinations are folders, not files.
#[must_use]
pub fn literal_outputs(files: &[FileEntry], version: &str) -> Vec<String> {
    let mut lock_files = config_files_to_lock_files(files, version);
    for target in lock_files.values_mut() {
        if let FileTarget::ExtractMap(map) = target {
            map.retain(|member, _| !is_member_selection(member));
        } else if let FileTarget::ExtractList(list) = target {
            list.retain(|member| !is_member_selection(member));
        }
    }
    flat_files(&lock_files)
}

/// A dependency's lock `files`, given what each selection matched.
///
/// A source that two selections place at the same output is kept once, under the first. An
/// archive whose members include a selection records [`FileTarget::Selected`].
///
/// # Errors
///
/// Returns [`VendorError::InvalidSelection`] for an output that cannot be rendered, or
/// [`VendorError::OutputCollision`] when two different sources would land on one path.
pub fn expanded_lock(
    name: &str,
    files: &[FileEntry],
    selections: &Selections,
    matched: &Matched,
    version: &str,
) -> Result<LockFiles> {
    let mut lock_files = config_files_to_lock_files(files, version);
    for archive in &selections.archives {
        lock_files.shift_remove(&archive.key);
    }
    let mut owners = Owners::new(name);
    for (input, target) in &lock_files {
        for output in outputs(target) {
            owners.claim(&output, input, None)?;
        }
    }

    for (selection, sources) in selections.repo.iter().zip(&matched.repo) {
        let mut placed = IndexMap::new();
        for source in sources {
            let output = selection
                .output(source, version)
                .map_err(|invalid| invalid.named(name))?;
            if owners.claim(&output, &selection.key, Some(("", source)))? {
                placed.insert(source.clone(), output);
            }
        }
        lock_files.insert(selection.key.clone(), FileTarget::ExtractMap(placed));
    }

    for (archive, members) in selections.archives.iter().zip(&matched.archives) {
        let mut declared = IndexMap::new();
        let mut taken = std::collections::HashSet::new();
        for ((key, member), sources) in archive.members.iter().zip(members) {
            let mut placed = IndexMap::new();
            match member {
                Member::Literal { member, output } => {
                    owners.claim(output, key, Some((&archive.key, member)))?;
                    taken.insert(member.clone());
                    placed.insert(member.clone(), output.clone());
                }
                Member::Selected(selection) => {
                    for source in sources {
                        if !taken.insert(source.clone()) {
                            continue;
                        }
                        let output = selection
                            .output(source, version)
                            .map_err(|invalid| invalid.named(name))?;
                        owners.claim(&output, key, Some((&archive.key, source)))?;
                        placed.insert(source.clone(), output);
                    }
                }
            }
            declared.insert(key.clone(), Placed(placed));
        }
        lock_files.insert(archive.key.clone(), FileTarget::Selected(declared));
    }
    Ok(lock_files)
}

/// Who writes each output, so two different sources never land on one path.
struct Owners<'a> {
    name: &'a str,
    /// Output → the key that writes it, and the archive and source file when a selection does.
    by_output: IndexMap<String, (String, Option<(String, String)>)>,
}

impl<'a> Owners<'a> {
    fn new(name: &'a str) -> Self {
        Self {
            name,
            by_output: IndexMap::new(),
        }
    }

    /// Records that `key` writes `output`. Returns `false` when the same source already does.
    fn claim(&mut self, output: &str, key: &str, source: Option<(&str, &str)>) -> Result<bool> {
        let source = source.map(|(origin, path)| (origin.to_owned(), path.to_owned()));
        match self.by_output.get(&collision_key(output)) {
            Some((_, Some(owner))) if source.as_ref() == Some(owner) => Ok(false),
            Some((first, _)) => Err(VendorError::OutputCollision {
                name: self.name.to_owned(),
                output: output.to_owned(),
                first: first.clone(),
                second: key.to_owned(),
            }),
            None => {
                self.by_output
                    .insert(collision_key(output), (key.to_owned(), source));
                Ok(true)
            }
        }
    }
}

/// What `selections` matched when `locked` was installed, or `None` if it lacks one of them.
#[must_use]
pub fn locked_matches(selections: &Selections, locked: &VendorLock) -> Option<Matched> {
    let repo = selections
        .repo
        .iter()
        .map(|selection| match locked.files.get(&selection.key)? {
            FileTarget::ExtractMap(map) => Some(map.keys().cloned().collect()),
            FileTarget::Rename(_) | FileTarget::ExtractList(_) | FileTarget::Selected(_) => None,
        })
        .collect::<Option<_>>()?;
    let archives = selections
        .archives
        .iter()
        .map(|archive| {
            let FileTarget::Selected(declared) = locked.files.get(&archive.key)? else {
                return None;
            };
            archive
                .members
                .iter()
                .map(|(key, member)| {
                    let placed = declared.get(key)?;
                    Some(match member {
                        Member::Literal { .. } => Vec::new(),
                        Member::Selected(_) => placed.keys().cloned().collect(),
                    })
                })
                .collect::<Option<Vec<_>>>()
        })
        .collect::<Option<_>>()?;
    Some(Matched { repo, archives })
}

/// How two outputs compare when deciding whether they collide.
///
/// Windows and macOS fold case by default, so names that differ only in case are one file.
fn collision_key(output: &str) -> String {
    let output = output.strip_prefix("./").unwrap_or(output);
    if cfg!(any(windows, target_os = "macos")) {
        output.to_lowercase()
    } else {
        output.to_owned()
    }
}

impl VendorLock {
    /// Every path the entry wrote into the dependency folder, relative to it, links included.
    #[must_use]
    pub fn outputs(&self) -> Vec<String> {
        let mut outputs = flat_files(&self.files);
        outputs.extend(self.bin.iter().cloned());
        outputs
    }
}

/// Every path written into the dependency folder, relative to it.
#[must_use]
pub fn flat_files(files: &LockFiles) -> Vec<String> {
    files.values().flat_map(outputs).collect()
}

/// The paths one target writes into the dependency folder.
fn outputs(target: &FileTarget) -> Vec<String> {
    match target {
        FileTarget::Rename(s) => vec![s.clone()],
        FileTarget::ExtractList(list) => list.clone(),
        FileTarget::ExtractMap(map) => map.values().cloned().collect(),
        FileTarget::Selected(declared) => declared
            .values()
            .flat_map(|matched| matched.values().cloned())
            .collect(),
    }
}

/// Reads and parses a lockfile.
///
/// # Errors
///
/// Returns [`VendorError::ReadFile`] if the file is missing, or [`VendorError::ParseConfig`]
/// if it is not a valid lockfile.
pub async fn read_lockfile(path: &Path) -> Result<Lockfile> {
    let data = tokio::fs::read_to_string(path)
        .await
        .map_err(|source| VendorError::ReadFile {
            path: path.to_path_buf(),
            source,
        })?;
    serde_json::from_str(&data).map_err(|e| VendorError::ParseConfig {
        path: path.display().to_string(),
        message: e.to_string(),
    })
}

/// Serialises a lockfile the way `JSON.stringify(value, null, 2)` does.
///
/// # Errors
///
/// Returns [`VendorError::SerializeConfig`] if the lockfile cannot be encoded.
pub fn to_json(lockfile: &Lockfile) -> Result<String> {
    serde_json::to_string_pretty(lockfile).map_err(|e| VendorError::SerializeConfig {
        path: "vendor-lock.json".to_owned(),
        message: e.to_string(),
    })
}

/// Upserts one dependency into the lockfile at `path`, creating it if needed.
///
/// Written with a trailing newline, matching the reference's install path.
///
/// # Errors
///
/// Returns [`VendorError::UnreadableLockfile`] for a lockfile that cannot be parsed, or
/// [`VendorError::SerializeConfig`] or [`VendorError::WriteFile`].
pub async fn write_lockfile(name: &str, lock: VendorLock, path: &Path) -> Result<()> {
    let mut lockfile = read_existing(path).await?;
    lockfile.insert(name.to_owned(), lock);
    let data = format!("{}\n", to_json(&lockfile)?);
    write_string(path, &data).await
}

/// Reads the lockfile at `path` for a write, as empty when there is none yet.
///
/// A lockfile that cannot be parsed is an error, so the write never replaces the entries it
/// could not read.
pub async fn read_existing(path: &Path) -> Result<Lockfile> {
    match read_lockfile(path).await {
        Err(VendorError::ReadFile { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(Lockfile::new())
        }
        Err(VendorError::ParseConfig { path, message }) => {
            Err(VendorError::UnreadableLockfile { path, message })
        }
        read => read,
    }
}

/// Marks `name`'s entry in the lockfile at `path` as pending and adds `incoming`'s files to it.
///
/// Links are left out: one is recorded only once it has been written, so a link that was refused
/// never names someone else's file as this entry's.
/// Without an entry, `incoming` itself is recorded, so a first install that stops part-way
/// still names every file it may have written.
///
/// Only the blobs of `kept` sources stay. Every other file is about to be rewritten, and a run
/// cut short may leave it half-written, so its old blob must not vouch for it.
///
/// The entry keeps its place, which keeps the lockfile's order stable across reinstalls.
///
/// # Errors
///
/// Returns [`VendorError::UnreadableLockfile`] for a lockfile that cannot be parsed, or
/// [`VendorError::SerializeConfig`] or [`VendorError::WriteFile`].
pub async fn mark_pending<S: std::hash::BuildHasher + Sync>(
    name: &str,
    path: &Path,
    incoming: VendorLock,
    kept: &std::collections::HashSet<String, S>,
) -> Result<()> {
    let mut lockfile = read_existing(path).await?;
    let Some(entry) = lockfile.get_mut(name) else {
        lockfile.insert(
            name.to_owned(),
            VendorLock {
                pending: true,
                blobs: IndexMap::new(),
                bin: Vec::new(),
                ..incoming
            },
        );
        return write_string(path, &format!("{}\n", to_json(&lockfile)?)).await;
    };
    entry.pending = true;
    entry.blobs.retain(|source, _| kept.contains(source));
    for (file, target) in incoming.files {
        match entry.files.get_mut(&file) {
            None => {
                entry.files.insert(file, target);
            }
            // One archive key can name different outputs across versions. Both sets are listed.
            Some(existing) if *existing != target => {
                let mut both = outputs(existing);
                for output in outputs(&target) {
                    if !both.contains(&output) {
                        both.push(output);
                    }
                }
                *existing = FileTarget::ExtractList(both);
            }
            Some(_) => {}
        }
    }
    write_string(path, &format!("{}\n", to_json(&lockfile)?)).await
}

/// Writes raw lockfile contents atomically, creating parent directories as needed.
///
/// # Errors
///
/// Returns [`VendorError::WriteFile`] if the file or its parent directories cannot be created.
pub async fn write_string(path: &Path, data: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| VendorError::WriteFile {
                path: parent.to_path_buf(),
                source,
            })?;
    }
    fsx::write_atomic(path, data)
        .await
        .map_err(|source| VendorError::WriteFile {
            path: path.to_path_buf(),
            source,
        })
}

/// Reads the entry for `name` as it stood before this run: the shared lockfile's, or, when
/// `singleLockfile` was just enabled, the one still sitting in the dependency's own folder.
///
/// Taken while preparing, before any download starts, so a concurrent commit rewriting the
/// shared file cannot hide it from the cleanup that follows.
#[cfg(test)]
pub async fn previous_entry(
    name: &str,
    folder: &Path,
    lockfile_path: &Path,
    single: bool,
) -> Option<VendorLock> {
    let found = read_entry(name, lockfile_path).await;
    previous_from(found, name, folder, lockfile_path, single).await
}

/// `name`'s entry in the lockfile at `path`, if the file reads and holds one.
pub async fn read_entry(name: &str, path: &Path) -> Option<VendorLock> {
    read_lockfile(path)
        .await
        .ok()
        .and_then(|mut lockfile| lockfile.shift_remove(name))
}

/// [`previous_entry`], given `found`, the entry already read from `lockfile_path`.
pub async fn previous_from(
    found: Option<VendorLock>,
    name: &str,
    folder: &Path,
    lockfile_path: &Path,
    single: bool,
) -> Option<VendorLock> {
    if found.is_some() || !single {
        return found;
    }
    let path = folder_lockfile(folder, lockfile_path).await?;
    let mut found = read_entry(name, &path).await?;
    // A `savePath` is relative to the lockfile that holds it. This one is being read from
    // somewhere other than the current lockfile (a shared lockfile that used to live here), so
    // pin it down now or it would later be resolved against the wrong directory.
    if let (Some(saved), Some(dir)) = (found.save_path.as_deref(), path.parent()) {
        found.save_path = Some(anchor(dir, saved).display().to_string());
    }
    Some(found)
}

/// Drops `name` from the dependency folder's own lockfile once `singleLockfile` has taken over
/// its entry, deleting the file when nothing else is in it. Best-effort: by now the shared
/// record is written.
pub async fn retire_folder_entry(name: &str, folder: &Path, shared: &Path) {
    let Some(path) = folder_lockfile(folder, shared).await else {
        return;
    };
    let Ok(mut lockfile) = read_lockfile(&path).await else {
        return;
    };
    if lockfile.shift_remove(name).is_none() {
        return;
    }
    if lockfile.is_empty() {
        let _ = tokio::fs::remove_file(&path).await;
    } else if let Ok(json) = to_json(&lockfile) {
        let _ = write_string(&path, &format!("{json}\n")).await;
    }
}

/// The dependency folder's own lockfile, when it exists and is not the shared one itself.
async fn folder_lockfile(folder: &Path, shared: &Path) -> Option<PathBuf> {
    let folder_lock = folder.join(LOCKFILE_NAME);
    let real = tokio::fs::canonicalize(&folder_lock).await.ok()?;
    match tokio::fs::canonicalize(shared).await {
        Ok(shared_real) if shared_real == real => None,
        _ => Some(folder_lock),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;

    use super::{
        LockFiles, Lockfile, VendorLock, config_files_to_lock_files, flat_files, mark_pending,
        previous_entry, read_lockfile, retire_folder_entry, save_path, saved_folder, to_json,
        write_lockfile,
    };
    use crate::model::{FileEntry, FileTarget};

    #[tokio::test]
    async fn a_lockfile_that_cannot_be_parsed_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vendor-lock.json");
        std::fs::write(&path, "{ broken").unwrap();
        let entry = VendorLock {
            repository: Some("r".to_owned()),
            url: None,
            version: "1".to_owned(),
            files: LockFiles::new(),
            blobs: indexmap::IndexMap::new(),
            bin: Vec::new(),
            installed: None,
            save_path: None,
            config: None,
            pending: false,
            values: indexmap::IndexMap::new(),
            shortcuts: Vec::new(),
            shortcut_targets: Vec::new(),
        };

        let error = write_lockfile("a", entry, &path).await.unwrap_err();
        assert!(
            error.to_string().contains("delete it to reinstall"),
            "{error}"
        );
        assert!(
            mark_pending("a", &path, VendorLock::default(), &HashSet::new())
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
    }

    #[tokio::test]
    async fn a_missing_lockfile_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vendor-lock.json");
        let entry = VendorLock {
            repository: Some("r".to_owned()),
            url: None,
            version: "1".to_owned(),
            files: LockFiles::new(),
            blobs: indexmap::IndexMap::new(),
            bin: Vec::new(),
            installed: None,
            save_path: None,
            config: None,
            pending: false,
            values: indexmap::IndexMap::new(),
            shortcuts: Vec::new(),
            shortcut_targets: Vec::new(),
        };

        mark_pending("a", &path, VendorLock::default(), &HashSet::new())
            .await
            .unwrap();
        write_lockfile("a", entry, &path).await.unwrap();

        assert!(read_lockfile(&path).await.unwrap().contains_key("a"));
    }

    #[tokio::test]
    async fn a_pending_entry_lists_both_versions_of_a_shared_archive_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vendor-lock.json");
        let files: Vec<FileEntry> =
            serde_json::from_str(r#"[{"a-{version}.zip": ["a-{version}"]}]"#).unwrap();
        let mut lockfile = Lockfile::new();
        lockfile.insert(
            "a".to_owned(),
            VendorLock {
                repository: Some("https://github.com/o/a".to_owned()),
                url: None,
                version: "1".to_owned(),
                files: config_files_to_lock_files(&files, "1"),
                blobs: indexmap::IndexMap::new(),
                bin: Vec::new(),
                installed: None,
                save_path: None,
                config: None,
                pending: false,
                values: indexmap::IndexMap::new(),
                shortcuts: Vec::new(),
                shortcut_targets: Vec::new(),
            },
        );
        std::fs::write(&path, to_json(&lockfile).unwrap()).unwrap();

        let incoming = VendorLock {
            files: config_files_to_lock_files(&files, "2"),
            ..VendorLock::default()
        };
        mark_pending("a", &path, incoming, &HashSet::new())
            .await
            .unwrap();

        let entry = &read_lockfile(&path).await.unwrap()["a"];
        assert!(entry.pending);
        assert_eq!(flat_files(&entry.files), ["a-1", "a-2"]);
    }

    #[tokio::test]
    async fn a_first_install_is_recorded_pending_with_the_files_it_may_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vendor-lock.json");
        let incoming = VendorLock {
            repository: Some("r".to_owned()),
            files: config_files_to_lock_files(&files(r#"["LICENSE"]"#), "1"),
            ..VendorLock::default()
        };

        mark_pending("a", &path, incoming, &HashSet::new())
            .await
            .unwrap();

        let entry = &read_lockfile(&path).await.unwrap()["a"];
        assert!(entry.pending);
        assert_eq!(entry.repository.as_deref(), Some("r"));
        assert_eq!(flat_files(&entry.files), ["LICENSE"]);
    }

    #[tokio::test]
    async fn a_pending_entry_keeps_only_the_blobs_of_kept_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vendor-lock.json");
        let mut lockfile = Lockfile::new();
        lockfile.insert(
            "a".to_owned(),
            VendorLock {
                blobs: [("kept", "k1"), ("rewritten", "r1")]
                    .into_iter()
                    .map(|(source, blob)| (source.to_owned(), blob.to_owned()))
                    .collect(),
                ..VendorLock::default()
            },
        );
        std::fs::write(&path, to_json(&lockfile).unwrap()).unwrap();

        let kept = HashSet::from(["kept".to_owned()]);
        mark_pending("a", &path, VendorLock::default(), &kept)
            .await
            .unwrap();

        let entry = &read_lockfile(&path).await.unwrap()["a"];
        assert_eq!(entry.blobs.keys().collect::<Vec<_>>(), ["kept"]);
    }

    #[tokio::test]
    async fn a_per_folder_entry_is_found_and_retired_when_moving_to_a_shared_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vendor/a");
        std::fs::create_dir_all(&folder).unwrap();
        let entry = |version: &str| VendorLock {
            repository: Some("r".to_owned()),
            url: None,
            version: version.to_owned(),
            files: config_files_to_lock_files(&files(r#"["LICENSE"]"#), version),
            blobs: indexmap::IndexMap::new(),
            bin: Vec::new(),
            installed: None,
            save_path: None,
            config: None,
            pending: false,
            values: indexmap::IndexMap::new(),
            shortcuts: Vec::new(),
            shortcut_targets: Vec::new(),
        };
        let mut folder_lock = Lockfile::new();
        folder_lock.insert("a".to_owned(), entry("1"));
        folder_lock.insert("b".to_owned(), entry("2"));
        std::fs::write(
            folder.join("vendor-lock.json"),
            to_json(&folder_lock).unwrap(),
        )
        .unwrap();
        let shared = dir.path().join("vendor-lock.json");

        assert_eq!(
            previous_entry("a", &folder, &shared, true).await,
            Some(entry("1"))
        );
        assert_eq!(previous_entry("a", &folder, &shared, false).await, None);

        retire_folder_entry("a", &folder, &shared).await;
        let left = std::fs::read_to_string(folder.join("vendor-lock.json")).unwrap();
        assert!(!left.contains("\"a\"") && left.contains("\"b\""));
        retire_folder_entry("b", &folder, &shared).await;
        assert!(!folder.join("vendor-lock.json").exists());
    }

    #[tokio::test]
    async fn retiring_never_touches_the_shared_lockfile_itself() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("vendor-lock.json");
        let mut lockfile = Lockfile::new();
        lockfile.insert(
            "a".to_owned(),
            VendorLock {
                repository: Some("r".to_owned()),
                url: None,
                version: "1".to_owned(),
                files: config_files_to_lock_files(&files(r#"["LICENSE"]"#), "1"),
                blobs: indexmap::IndexMap::new(),
                bin: Vec::new(),
                installed: None,
                save_path: Some(".".to_owned()),
                config: None,
                pending: false,
                values: indexmap::IndexMap::new(),
                shortcuts: Vec::new(),
                shortcut_targets: Vec::new(),
            },
        );
        std::fs::write(&shared, to_json(&lockfile).unwrap()).unwrap();

        retire_folder_entry("a", dir.path(), &shared).await;
        assert!(read_lockfile(&shared).await.unwrap().contains_key("a"));
    }

    #[test]
    fn save_path_is_relative_when_inside_or_within_two_hops_else_absolute() {
        let lock_dir = Path::new("/p/a/b");
        let project = Path::new("/p/a");
        let rel = |folder: &str| save_path(lock_dir, project, Path::new(folder));
        assert_eq!(rel("/p/a/b"), ".");
        assert_eq!(rel("/p/a/b/vendor/fzf"), "vendor/fzf");
        assert_eq!(rel("/p/a/other"), "../other");
        assert_eq!(rel("/p/a"), "..");
        assert_eq!(rel("/p/x/y"), "../../x/y");
        assert_eq!(Path::new(&rel("/x/y")), Path::new("/x/y"));
    }

    #[test]
    fn save_path_stays_relative_inside_the_project_however_deep_the_lockfile_is() {
        let rel = |lock_dir: &str, folder: &str| {
            save_path(Path::new(lock_dir), Path::new("/p"), Path::new(folder))
        };
        assert_eq!(rel("/p/locks/a/b", "/p/vendor/A"), "../../../vendor/A");
        // Outside the project the two-hop limit still applies.
        assert_eq!(
            Path::new(&rel("/p/locks/a/b", "/q/vendor/A")),
            Path::new("/q/vendor/A")
        );
    }

    #[tokio::test]
    async fn a_fallback_entrys_save_path_is_pinned_to_the_lockfile_it_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vendor/a");
        std::fs::create_dir_all(&folder).unwrap();
        // An earlier shared lockfile that lived in the folder: its `savePath` is relative to it.
        let mut earlier = Lockfile::new();
        earlier.insert(
            "a".to_owned(),
            VendorLock {
                repository: Some("r".to_owned()),
                url: None,
                version: "1".to_owned(),
                files: config_files_to_lock_files(&files(r#"["LICENSE"]"#), "1"),
                blobs: indexmap::IndexMap::new(),
                bin: Vec::new(),
                installed: None,
                save_path: Some(".".to_owned()),
                config: None,
                pending: false,
                values: indexmap::IndexMap::new(),
                shortcuts: Vec::new(),
                shortcut_targets: Vec::new(),
            },
        );
        std::fs::write(folder.join("vendor-lock.json"), to_json(&earlier).unwrap()).unwrap();
        let shared = dir.path().join("vendor-lock.json");

        let found = previous_entry("a", &folder, &shared, true).await.unwrap();
        let saved = saved_folder(dir.path(), &found).unwrap();
        assert_eq!(saved, folder);
    }

    fn files(json: &str) -> Vec<FileEntry> {
        serde_json::from_str(json).expect("valid files array")
    }

    #[test]
    fn simple_entries_map_to_their_basename() {
        let lock = config_files_to_lock_files(&files(r#"["dist/coloris.min.js"]"#), "v1.0.0");
        assert_eq!(
            lock["dist/coloris.min.js"],
            FileTarget::Rename("coloris.min.js".to_owned())
        );
    }

    #[test]
    fn member_maps_of_one_archive_are_recorded_together() {
        let lock = config_files_to_lock_files(
            &files(r#"["LICENSE", {"a.zip": {"x": "x"}}, {"a.zip": {"y": "z"}}]"#),
            "0.38.0",
        );
        let keys: Vec<_> = lock.keys().map(String::as_str).collect();
        assert_eq!(keys, ["LICENSE", "a.zip"]);
        assert_eq!(flat_files(&lock), ["LICENSE", "x", "z"]);
    }

    #[test]
    fn version_is_substituted_in_values_but_not_keys() {
        let lock = config_files_to_lock_files(
            &files(r#"[{"{release}/fzf-{version}.zip": {"fzf.exe": "fzf-{version}.exe"}}]"#),
            "v0.38.0",
        );
        let (key, value) = lock.first().unwrap();
        assert_eq!(key, "{release}/fzf-{version}.zip");
        let FileTarget::ExtractMap(map) = value else {
            panic!("expected an extract map");
        };
        assert_eq!(map["fzf.exe"], "fzf-0.38.0.exe");
    }

    #[test]
    fn flat_files_collects_every_output_path() {
        let lock = config_files_to_lock_files(
            &files(r#"["a/one", {"b.zip": ["x", "y"], "c.zip": {"i": "o"}}]"#),
            "",
        );
        assert_eq!(flat_files(&lock), ["one", "x", "y", "o"]);
    }

    #[test]
    fn literal_outputs_leave_out_folders_and_patterns() {
        let files = files(
            r#"["docs/", "a/one", {"b.zip": ["x", "dir/", "*.txt"], "c.zip": {"i": "o", "f/*.ttf": "./", "d/": "doc/"}}]"#,
        );
        assert_eq!(super::literal_outputs(&files, ""), ["one", "x", "o"]);
    }

    fn selected(json: &str) -> LockFiles {
        serde_json::from_str(json).expect("lock files")
    }

    #[test]
    fn a_folder_is_written_once_with_paths_relative_to_it() {
        let old = r#"{"go.tar.gz": {"go/": {
            "go/bin/go": "libexec/go/bin/go",
            "go/VERSION": "libexec/go/VERSION"
        }}}"#;
        let lock = selected(old);
        let written = serde_json::to_value(&lock).unwrap();
        assert_eq!(
            written,
            serde_json::json!({"go.tar.gz": {"go/": {
                "from": "go/",
                "to": "libexec/go/",
                "files": ["bin/go", "VERSION"]
            }}})
        );
        assert_eq!(selected(&written.to_string()), lock);
        assert_eq!(
            flat_files(&lock),
            ["libexec/go/bin/go", "libexec/go/VERSION"]
        );
    }

    #[test]
    fn pairs_without_a_shared_folder_are_written_one_by_one() {
        let lock = selected(
            r#"{"a.zip": {
                "*.exe": {"x/one.exe": "one.exe", "y/two.exe": "bin/two.exe"},
                "tool": {"tool": "tool"}
            }}"#,
        );
        let written = serde_json::to_value(&lock).unwrap();
        assert_eq!(
            written["a.zip"]["*.exe"],
            serde_json::json!({"x/one.exe": "one.exe", "y/two.exe": "bin/two.exe"})
        );
        assert_eq!(
            written["a.zip"]["tool"],
            serde_json::json!({"tool": "tool"})
        );
    }

    #[test]
    fn sources_that_part_inside_a_character_still_share_their_folder() {
        let lock = selected(r#"{"a.zip": {"d/": {"d/é": "o/é", "d/è": "o/è"}}}"#);
        let written = serde_json::to_value(&lock).unwrap();
        assert_eq!(written["a.zip"]["d/"]["from"], "d/");
        assert_eq!(selected(&written.to_string()), lock);
    }

    #[test]
    fn serialisation_matches_json_stringify_with_two_spaces() {
        let mut lockfile = Lockfile::new();
        lockfile.insert(
            "fzf".to_owned(),
            VendorLock {
                repository: Some("https://github.com/junegunn/fzf".to_owned()),
                url: None,
                version: "0.38.0".to_owned(),
                files: config_files_to_lock_files(&files(r#"["LICENSE"]"#), "0.38.0"),
                blobs: indexmap::IndexMap::new(),
                bin: Vec::new(),
                installed: None,
                save_path: None,
                config: None,
                pending: false,
                values: indexmap::IndexMap::new(),
                shortcuts: Vec::new(),
                shortcut_targets: Vec::new(),
            },
        );
        assert_eq!(
            to_json(&lockfile).unwrap(),
            "{\n  \"fzf\": {\n    \"repository\": \"https://github.com/junegunn/fzf\",\n    \
             \"version\": \"0.38.0\",\n    \"files\": {\n      \"LICENSE\": \"LICENSE\"\n    \
             }\n  }\n}"
        );
    }

    #[test]
    fn map_equality_ignores_key_order_but_arrays_stay_ordered() {
        let a = config_files_to_lock_files(&files(r#"[{"x": "1", "y": "2"}]"#), "");
        let b = config_files_to_lock_files(&files(r#"[{"y": "2", "x": "1"}]"#), "");
        assert_eq!(a, b);

        let c = config_files_to_lock_files(&files(r#"[{"z.zip": ["a", "b"]}]"#), "");
        let d = config_files_to_lock_files(&files(r#"[{"z.zip": ["b", "a"]}]"#), "");
        assert_ne!(c, d);
    }
}
