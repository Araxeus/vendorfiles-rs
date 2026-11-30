//! What an install would do, worked out without downloading or writing anything.
//!
//! An offline plan asks nothing at all. It takes the pinned or configured version, and leaves
//! release assets as the names or patterns the config gives, unsized.
//!
//! The plan costs the version lookup a real install makes first. A release asset's size comes
//! with that lookup, and a `url` file's size costs one request that is dropped once its headers
//! arrive. A repository file goes unsized, since asking for its size would spend API quota.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::lockfile::{LockFiles, VendorLock, previous_from, read_entry, saved_folder};
use crate::model::{Dependency, FileSpec, FileTarget, Source, flatten_files};
use crate::ops::{InstallOptions, Session, SyncOptions};
use crate::selection::{is_member_selection, is_selection};
use crate::template::{is_release_path, replace_version, strip_release_prefix};
use crate::url_source;

/// One file an install would download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedDownload {
    /// The release asset, repository path or URL fetched.
    pub source: String,
    /// Its size in bytes, when known without downloading it.
    pub size: Option<u64>,
    /// What it puts in the dependency folder, relative to it. A folder or pattern's matches
    /// are known only when it installs, so they are left out.
    pub outputs: Vec<String>,
    /// Whether it selects a folder or pattern, itself or among its archive members.
    pub selection: bool,
}

/// Whether an install runs an installer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannedInstaller {
    /// It keeps files in its folder instead.
    None,
    /// It runs one.
    Runs,
    /// It would, but the config is not trusted.
    Refused,
}

/// What installing a dependency would do.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InstallPlan {
    /// The dependency's name in the config.
    pub name: String,
    /// Where a person can look the dependency up.
    pub link: String,
    /// The version the config holds now, if any.
    pub previous_version: Option<String>,
    /// The version it would install. Empty for an unversioned `url` dependency.
    pub version: String,
    /// Where its files would go.
    pub folder: PathBuf,
    /// Whether it is already installed at this version, so nothing would change.
    pub up_to_date: bool,
    /// Whether its config entry would change, like a new version written into it.
    pub config_change: bool,
    /// Whether it runs an installer instead of keeping files, and whether it may.
    pub installer: PlannedInstaller,
    /// Empty when it is up to date, since nothing would be fetched.
    pub downloads: Vec<PlannedDownload>,
    /// Commands it would expose at the top of the folder.
    pub links: Vec<String>,
    /// Where it would write menu shortcuts.
    pub shortcuts: Vec<PathBuf>,
    /// Files the last install left that this one would delete without writing again.
    pub removed: Vec<PathBuf>,
    /// Where it would write outside its config's folder, which needs trust first. Empty for a
    /// trusted config.
    pub untrusted: Vec<PathBuf>,
}

impl InstallPlan {
    /// The bytes every sized download adds up to, and whether any download is unsized.
    #[must_use]
    pub fn total_size(&self) -> (u64, bool) {
        let known = self.downloads.iter().filter_map(|d| d.size).sum();
        let unknown = self.downloads.iter().any(|d| d.size.is_none());
        (known, unknown)
    }
}

impl Session {
    /// Works out what installing `dependency` would do. `offline` asks nothing of the network.
    ///
    /// # Errors
    ///
    /// Returns what a real install would fail with before downloading: a failed version lookup,
    /// or a release asset that is missing or matched more than once.
    pub async fn plan_install(
        &self,
        dependency: Dependency,
        options: &InstallOptions,
        offline: bool,
    ) -> Result<InstallPlan> {
        let mut dependency = dependency;
        let version = if offline {
            options
                .new_version
                .clone()
                .filter(|version| !version.is_empty())
                .or_else(|| dependency.version.clone())
                .unwrap_or_default()
        } else {
            let version = self.decide_version(&dependency, options).await?;
            self.attach_values(&mut dependency, &version).await?;
            version
        };

        let folder = self
            .workspace
            .dependency_folder(dependency.folder_key(), &dependency.name);
        let lockfile_path = self.workspace.lockfile_path(&folder);
        let config_change = self.entry_change(&dependency, &version).any();
        let locked = read_entry(&dependency.name, &lockfile_path).await;
        let up_to_date = !options.force
            && !config_change
            && !self.needs_update(
                &dependency,
                locked.as_ref(),
                &lockfile_path,
                &folder,
                &version,
            );

        // An up-to-date dependency fetches nothing, so its downloads cost no lookups.
        let mut downloads = Vec::new();
        if !up_to_date {
            for spec in flatten_files(&dependency.files) {
                downloads.push(
                    self.planned_download(&dependency, &spec, &version, offline)
                        .await?,
                );
            }
        }

        let installer = dependency.installer.is_some();
        let links: Vec<String> = if installer {
            Vec::new()
        } else {
            dependency
                .links()
                .into_iter()
                .map(|link| link.file)
                .collect()
        };

        let removed = if up_to_date {
            Vec::new()
        } else {
            let previous = previous_from(
                locked,
                &dependency.name,
                &folder,
                &lockfile_path,
                self.workspace.config.single_lockfile.is_some(),
            )
            .await;
            previous
                .map(|previous| {
                    removed(
                        &dependency,
                        &previous,
                        &downloads,
                        &links,
                        &folder,
                        &lockfile_path,
                    )
                })
                .unwrap_or_default()
        };

        let need = (!up_to_date)
            .then(|| self.untrusted(&dependency, &folder, &lockfile_path, &downloads))
            .flatten();

        Ok(InstallPlan {
            name: dependency.name.clone(),
            link: dependency.link().into_owned(),
            previous_version: dependency.version.clone(),
            version,
            folder,
            up_to_date,
            config_change,
            installer: match (installer, &need) {
                (false, _) => PlannedInstaller::None,
                (true, None) => PlannedInstaller::Runs,
                (true, Some(_)) => PlannedInstaller::Refused,
            },
            downloads,
            links,
            shortcuts: crate::shortcuts::names(&dependency.name, &dependency.shortcuts)
                .iter()
                .filter_map(|name| crate::shortcuts::location(name))
                .collect(),
            removed,
            untrusted: need.map(|need| need.outside).unwrap_or_default(),
        })
    }

    /// What installing `dependency` needs trust for, or `None` when the config is trusted or
    /// the user trusted exactly this before.
    fn untrusted(
        &self,
        dependency: &Dependency,
        folder: &Path,
        lockfile_path: &Path,
        downloads: &[PlannedDownload],
    ) -> Option<crate::trust::Need> {
        if self.trust {
            return None;
        }
        let config = &self.workspace.file.settings.path;
        let writes = [folder.to_path_buf(), lockfile_path.to_path_buf()]
            .into_iter()
            .chain(
                downloads
                    .iter()
                    .flat_map(|download| &download.outputs)
                    .map(|output| crate::fsx::anchor(folder, output)),
            );
        let project = config.parent().unwrap_or_else(|| Path::new("."));
        crate::trust::Need::of(dependency, project, writes).filter(|need| !need.is_recorded(config))
    }

    /// Plans every dependency the way `sync` or `update` would treat it, in config order.
    ///
    /// The lookups run concurrently, as in a real run.
    ///
    /// # Errors
    ///
    /// Returns the first error in config order: an invalid entry, or what
    /// [`plan_install`](Self::plan_install) failed with.
    pub async fn plan_all(&self, options: &SyncOptions, offline: bool) -> Result<Vec<InstallPlan>> {
        let mut planned = Vec::with_capacity(self.workspace.dependencies.len());
        for (name, raw) in &self.workspace.dependencies {
            raw.validate(name)?;
            let dependency = raw.resolve(name)?;
            let install = InstallOptions {
                should_update: !dependency.locked && options.should_update,
                force: options.force,
                ..InstallOptions::default()
            };
            planned.push((dependency, install));
        }
        futures_util::future::join_all(planned.into_iter().map(
            |(dependency, install)| async move {
                Box::pin(self.plan_install(dependency, &install, offline)).await
            },
        ))
        .await
        .into_iter()
        .collect()
    }

    async fn planned_download(
        &self,
        dependency: &Dependency,
        spec: &FileSpec,
        version: &str,
        offline: bool,
    ) -> Result<PlannedDownload> {
        let selected = !dependency.is_url() && is_selection(&spec.input);
        let (outputs, members_selected) = if selected {
            (Vec::new(), false)
        } else {
            outputs(spec, version)
        };
        let (source, size) = match &dependency.source {
            _ if selected => (spec.input.clone(), None),
            // Without a version there is nothing to put in the name, so it stays as written.
            Source::GitHub(_) if offline && is_release_path(&spec.input) => {
                let asset = if version.is_empty() {
                    spec.input.clone()
                } else {
                    replace_version(&spec.input, version)
                };
                (strip_release_prefix(&asset), None)
            }
            Source::GitHub(repo) if is_release_path(&spec.input) => {
                let asset = strip_release_prefix(&replace_version(&spec.input, version));
                let (name, size) = self
                    .github
                    .release_asset(repo, &asset, version, dependency.release_regex.as_deref())
                    .await?;
                (name, Some(size))
            }
            // Fetched by its path as written, at the version's ref.
            Source::GitHub(_) => (spec.input.clone(), None),
            Source::Url(source) => {
                let url = source.download_url(&spec.input, version);
                let size = if offline {
                    None
                } else {
                    url_source::content_length(self.github.http(), &url).await
                };
                (url, size)
            }
        };
        Ok(PlannedDownload {
            source,
            size,
            outputs,
            selection: selected || members_selected,
        })
    }
}

/// The files `previous` left that an install writing `downloads` and `links` would delete.
fn removed(
    dependency: &Dependency,
    previous: &VendorLock,
    downloads: &[PlannedDownload],
    links: &[String],
    folder: &Path,
    lockfile_path: &Path,
) -> Vec<PathBuf> {
    let mut rewritten: HashSet<String> = downloads
        .iter()
        .flat_map(|download| download.outputs.iter())
        .chain(links)
        .cloned()
        .collect();
    rewritten.extend(rematched(dependency, &previous.files));
    let lock_dir = lockfile_path.parent().unwrap_or_else(|| Path::new("."));
    let old_folder = saved_folder(lock_dir, previous).unwrap_or_else(|| folder.to_path_buf());
    previous
        .outputs()
        .into_iter()
        .filter(|file| !rewritten.contains(file))
        .map(|file| crate::fsx::anchor(&old_folder, &file))
        .filter(|path| std::fs::symlink_metadata(path).is_ok())
        .collect()
}

/// What one file spec puts in the dependency folder, relative to it, as the lockfile records it,
/// and whether it also extracts a folder or pattern of members, whose outputs are left out.
fn outputs(spec: &FileSpec, version: &str) -> (Vec<String>, bool) {
    if let FileTarget::Rename(output) = &spec.output {
        return (vec![replace_version(output, version)], false);
    }
    let pairs = spec.output.extraction_pairs().unwrap_or_default();
    let (selected, named): (Vec<_>, Vec<_>) = pairs
        .into_iter()
        .partition(|(member, _)| is_member_selection(member));
    let outputs = named
        .into_iter()
        .map(|(_, to)| replace_version(&to, version))
        .collect();
    (outputs, !selected.is_empty())
}

/// What the last install matched with a folder or pattern the config still declares. An install
/// matches those again, so they are written rather than deleted.
fn rematched(dependency: &Dependency, previous: &LockFiles) -> Vec<String> {
    let specs = flatten_files(&dependency.files);
    let still_declared = |key: &str, member: &str| {
        specs.iter().any(|spec| {
            spec.input == key
                && (is_selection(key)
                    || spec
                        .output
                        .extraction_pairs()
                        .unwrap_or_default()
                        .iter()
                        .any(|(declared, _)| declared == member))
        })
    };
    previous
        .iter()
        .flat_map(|(key, target)| match target {
            // An archive's members.
            FileTarget::Selected(declared) => declared
                .iter()
                .filter(|(member, _)| still_declared(key, member))
                .flat_map(|(_, matched)| matched.values().cloned())
                .collect(),
            // A repository folder or pattern.
            FileTarget::ExtractMap(placed) if is_selection(key) && still_declared(key, "") => {
                placed.values().cloned().collect()
            }
            _ => Vec::new(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use crate::config::Workspace;
    use crate::github::GitHubClient;
    use crate::ops::{InstallOptions, Session, SyncOptions};
    use crate::progress::Reporter;
    use crate::test_server::{route, serve};

    async fn session(dir: &Path, dependency: &serde_json::Value) -> Session {
        let config = json!({ "vendorDependencies": { "tool": dependency } });
        std::fs::write(dir.join("vendor.json"), config.to_string()).unwrap();
        let workspace = Workspace::load(dir.to_str()).await.unwrap();
        let github = GitHubClient::new(None).unwrap();
        Session::with_reporter(github, workspace, Reporter::new(false))
    }

    async fn plan(session: &Session) -> super::InstallPlan {
        let dependency = session.workspace.dependencies["tool"]
            .resolve("tool")
            .unwrap();
        session
            .plan_install(dependency, &InstallOptions::default(), false)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_repository_file_is_planned_without_asking_github() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(
            dir.path(),
            &json!({
                "repository": "https://github.com/a/b",
                "version": "v1",
                "files": ["LICENSE", { "docs/guide.md": "notes.md" }],
            }),
        )
        .await;
        let plan = plan(&session).await;
        assert_eq!(plan.version, "v1");
        assert!(!plan.up_to_date);
        let planned: Vec<_> = plan
            .downloads
            .iter()
            .map(|d| (d.source.as_str(), d.size, d.outputs.clone()))
            .collect();
        assert_eq!(
            planned,
            [
                ("LICENSE", None, vec!["LICENSE".to_owned()]),
                ("docs/guide.md", None, vec!["notes.md".to_owned()]),
            ]
        );
        let real = crate::fsx::real_path(dir.path()).unwrap();
        assert_eq!(plan.folder, real.join("vendor").join("tool"));
    }

    #[tokio::test]
    async fn a_repository_folder_still_declared_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vendor/tool");
        std::fs::create_dir_all(folder.join("myfonts/sub")).unwrap();
        std::fs::write(folder.join("myfonts/a.ttf"), "a").unwrap();
        std::fs::write(folder.join("myfonts/sub/b.ttf"), "b").unwrap();
        let lock = json!({ "tool": {
            "repository": "https://github.com/a/b",
            "version": "v1",
            "files": { "fonts/": {
                "fonts/a.ttf": "myfonts/a.ttf",
                "fonts/sub/b.ttf": "myfonts/sub/b.ttf",
            }},
        }});
        std::fs::write(folder.join("vendor-lock.json"), lock.to_string()).unwrap();
        let session = session(
            dir.path(),
            &json!({
                "repository": "https://github.com/a/b",
                "version": "v2",
                "files": [{ "fonts/": "myfonts/" }],
            }),
        )
        .await;

        let planned = plan(&session).await;
        assert!(!planned.up_to_date);
        assert_eq!(planned.removed, Vec::<std::path::PathBuf>::new());
    }

    #[tokio::test]
    async fn a_url_file_is_sized_and_an_installed_one_is_up_to_date() {
        let base = serve(vec![
            route("/a.txt", 200, "", b"hello"),
            route("/b.txt", 200, "", b"hi"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let both = json!({
            "url": base, "version": "1",
            "files": [{ "{url}/a.txt": "a.txt" }, { "{url}/b.txt": "b.txt" }],
        });
        let mut session = session(dir.path(), &both).await;
        let planned = plan(&session).await;
        assert_eq!(planned.total_size(), (7, false));
        assert!(!planned.up_to_date);

        session
            .sync(SyncOptions {
                should_update: false,
                force: false,
                mode: crate::ops::Mode::Install,
            })
            .await
            .unwrap();
        assert!(plan(&session).await.up_to_date);

        // Dropping a file deletes it, and keeps the one written again.
        let one = json!({ "url": base, "version": "1", "files": [{ "{url}/a.txt": "a.txt" }] });
        let session = super::tests::session(dir.path(), &one).await;
        let planned = plan(&session).await;
        assert!(!planned.up_to_date);
        assert_eq!(planned.removed, [planned.folder.join("b.txt")]);
    }
}
