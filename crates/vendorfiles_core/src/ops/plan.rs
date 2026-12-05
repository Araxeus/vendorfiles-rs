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
use crate::lockfile::LockFiles;
use crate::model::{Dependency, Fetch, FileOutput, FileSpec, FileTarget, Placement, flatten_files};
use crate::ops::clear::removals;
use crate::ops::install::Prepared;
use crate::ops::{InstallOptions, Session, SyncOptions};
use crate::selection::{is_member_selection, is_selection};
use crate::template::{replace_version, strip_release_prefix};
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

        let progress = std::sync::Arc::new(crate::progress::Dependency::detached(&dependency.name));
        let prepared = self
            .prepare(dependency, options.clone(), version, progress)
            .await;
        let up_to_date = !prepared.needs_update;
        let config_change = self
            .entry_change(&prepared.dependency, &prepared.version)
            .any();

        // An up-to-date dependency fetches nothing, so its downloads cost no lookups.
        let mut downloads = Vec::new();
        let installs = options.mode == crate::ops::Mode::Install;
        if installs && !up_to_date {
            for (fetch, spec) in prepared.dependency.specs() {
                let planned = self.planned_download(
                    &prepared.dependency,
                    fetch,
                    &spec,
                    &prepared.version,
                    offline,
                );
                downloads.push(planned.await?);
            }
        }

        let links = if installs {
            prepared.dependency.link_files()
        } else {
            Vec::new()
        };
        let removed = if up_to_date || !installs {
            Vec::new()
        } else {
            removed(&prepared, &downloads, &links)
        };

        let Prepared {
            dependency,
            version,
            folder,
            lockfile_path,
            ..
        } = prepared;
        let need = (installs && !up_to_date)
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
            installer: match (&dependency.placement, &need) {
                _ if !installs => PlannedInstaller::None,
                (Placement::Files { .. } | Placement::Fonts, _) => PlannedInstaller::None,
                (Placement::Installer(_), None) => PlannedInstaller::Runs,
                (Placement::Installer(_), Some(_)) => PlannedInstaller::Refused,
            },
            downloads,
            links,
            shortcuts: if installs {
                crate::shortcuts::names(&dependency.name, dependency.placement.shortcuts())
                    .iter()
                    .filter_map(|name| crate::shortcuts::location(name))
                    .collect()
            } else {
                Vec::new()
            },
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
        let planned = self.plans(options)?;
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
        fetch: Fetch<'_>,
        spec: &FileSpec,
        version: &str,
        offline: bool,
    ) -> Result<PlannedDownload> {
        let selected = matches!(fetch, Fetch::RepoSelection(_));
        let (outputs, members_selected) = if selected {
            (Vec::new(), false)
        } else {
            outputs(spec, version)
        };
        let (source, size) = match fetch {
            // Fetched by its path as written, at the version's ref.
            Fetch::RepoSelection(_) | Fetch::RepoFile(_) => (spec.input.clone(), None),
            // Without a version there is nothing to put in the name, so it stays as written.
            Fetch::ReleaseAsset(_) if offline => {
                let asset = if version.is_empty() {
                    spec.input.clone()
                } else {
                    replace_version(&spec.input, version)
                };
                (strip_release_prefix(&asset), None)
            }
            Fetch::ReleaseAsset(repo) => {
                let asset = strip_release_prefix(&replace_version(&spec.input, version));
                let (name, size) = self
                    .github
                    .release_asset(repo, &asset, version, dependency.release_regex.as_deref())
                    .await?;
                (name, Some(size))
            }
            Fetch::Url(source) => {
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

/// The files the last install left that an install writing `downloads` and `links` would
/// delete without writing again.
fn removed(prepared: &Prepared, downloads: &[PlannedDownload], links: &[String]) -> Vec<PathBuf> {
    let Some(previous) = &prepared.previous else {
        return Vec::new();
    };
    let mut rewritten: HashSet<String> = downloads
        .iter()
        .flat_map(|download| download.outputs.iter())
        .chain(links)
        .cloned()
        .collect();
    rewritten.extend(rematched(&prepared.dependency, &previous.files));
    let rewritten: HashSet<_> = rewritten
        .iter()
        .map(|file| crate::fsx::anchor(&prepared.folder, file))
        .collect();
    removals(prepared, &HashSet::new())
        .map(|(old_folder, files)| {
            files
                .iter()
                .map(|file| crate::fsx::anchor(&old_folder, file))
                .filter(|path| !rewritten.contains(path))
                .collect()
        })
        .unwrap_or_default()
}

/// What one file spec puts in the dependency folder, relative to it, as the lockfile records it,
/// and whether it also extracts a folder or pattern of members, whose outputs are left out.
fn outputs(spec: &FileSpec, version: &str) -> (Vec<String>, bool) {
    let pairs = match spec.output.output() {
        FileOutput::File(output) => return (vec![replace_version(&output, version)], false),
        FileOutput::Members(pairs) => pairs,
    };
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
                mode: crate::ops::Mode::Install,
                ..SyncOptions::default()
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
    #[tokio::test]
    async fn config_only_preview_never_contacts_the_asset() {
        let (base, hits) = crate::test_server::serve_counted(Vec::new());
        let dir = tempfile::tempdir().unwrap();
        let session = session(
            dir.path(),
            &json!({"url": base, "version":"1", "files":[{"{url}":"f.txt"}]}),
        )
        .await;
        let dependency = session.workspace.dependencies["tool"]
            .resolve("tool")
            .unwrap();
        let options = InstallOptions {
            mode: crate::ops::Mode::ConfigOnly,
            new_version: Some("2".into()),
            ..InstallOptions::default()
        };
        let plan = session
            .plan_install(dependency, &options, false)
            .await
            .unwrap();
        assert!(plan.config_change);
        assert_eq!(plan.downloads.len(), 0);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn preview_lists_old_output_when_the_folder_moves() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(
            dir.path(),
            &json!({"repository":"https://github.com/a/b","version":"2","files":["f.txt"]}),
        )
        .await;
        session.workspace.config.single_lockfile = Some(".".into());
        let old = session
            .workspace
            .file
            .settings
            .path
            .parent()
            .unwrap()
            .join("old");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("f.txt"), "old").unwrap();
        std::fs::write(dir.path().join("vendor-lock.json"), json!({"tool":{"repository":"https://github.com/a/b","version":"1","files":{"f.txt":"f.txt"},"savePath":"old"}}).to_string()).unwrap();
        assert_eq!(plan(&session).await.removed, [old.join("f.txt")]);
    }
}
