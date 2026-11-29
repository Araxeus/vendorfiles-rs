//! What an install would do, worked out without downloading or writing anything.
//!
//! The plan costs the version lookup a real install makes first. A release asset's size comes
//! with that lookup, and a `url` file's size costs one request that is dropped once its headers
//! arrive. A repository file goes unsized, since asking for its size would spend API quota.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::lockfile::{previous_entry, saved_folder};
use crate::model::{Dependency, FileSpec, FileTarget, Source, flatten_files};
use crate::ops::{InstallOptions, Session};
use crate::selection::is_selection;
use crate::template::{is_release_path, replace_version, strip_release_prefix};
use crate::url_source;

/// One file an install would download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedDownload {
    /// The release asset, repository path or URL fetched.
    pub source: String,
    /// Its size in bytes, when known without downloading it.
    pub size: Option<u64>,
    /// What it puts in the dependency folder, relative to it. Empty for a folder or pattern,
    /// whose matches are listed only when it installs.
    pub outputs: Vec<String>,
    /// Whether `source` is a folder or pattern rather than one file.
    pub selection: bool,
}

/// What installing a dependency would do.
#[derive(Debug, Clone)]
pub struct InstallPlan {
    /// The version it would install. Empty for an unversioned `url` dependency.
    pub version: String,
    /// Where its files would go.
    pub folder: PathBuf,
    /// Whether it is already installed at this version, so nothing would change.
    pub up_to_date: bool,
    /// Whether it runs an installer instead of keeping files.
    pub installer: bool,
    /// Whether that installer would be refused, because the config is not the user's own.
    pub installer_refused: bool,
    pub downloads: Vec<PlannedDownload>,
    /// Commands it would expose at the top of the folder.
    pub links: Vec<String>,
    /// Start menu shortcuts it would write.
    pub shortcuts: Vec<String>,
    /// Files the last install left that this one would delete without writing again.
    pub removed: Vec<PathBuf>,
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
    /// Works out what installing `dependency` would do.
    ///
    /// # Errors
    ///
    /// Returns what a real install would fail with before downloading: a failed version lookup,
    /// or a release asset that is missing or matched more than once.
    pub async fn plan_install(
        &self,
        dependency: Dependency,
        options: &InstallOptions,
    ) -> Result<InstallPlan> {
        let mut dependency = dependency;
        let version = self.decide_version(&dependency, options).await?;
        self.attach_values(&mut dependency, &version).await?;

        let folder = self
            .workspace
            .dependency_folder(dependency.folder_key(), &dependency.name);
        let lockfile_path = self.workspace.lockfile_path(&folder);
        let up_to_date = !options.force
            && !self.entry_change(&dependency, &version).any()
            && !self
                .needs_update(&dependency, &lockfile_path, &folder, &version)
                .await;

        let mut downloads = Vec::new();
        for spec in flatten_files(&dependency.files) {
            downloads.push(self.planned_download(&dependency, &spec, &version).await?);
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
            let previous = previous_entry(
                &dependency.name,
                &folder,
                &lockfile_path,
                self.workspace.config.single_lockfile.is_some(),
            )
            .await;
            let rewritten: HashSet<&str> = downloads
                .iter()
                .flat_map(|download| download.outputs.iter())
                .chain(&links)
                .map(String::as_str)
                .collect();
            let lock_dir = lockfile_path.parent().unwrap_or_else(|| Path::new("."));
            previous
                .map(|previous| {
                    let old_folder =
                        saved_folder(lock_dir, &previous).unwrap_or_else(|| folder.clone());
                    previous
                        .outputs()
                        .into_iter()
                        .filter(|file| !rewritten.contains(file.as_str()))
                        .map(|file| crate::fsx::anchor(&old_folder, &file))
                        .filter(|path| std::fs::symlink_metadata(path).is_ok())
                        .collect()
                })
                .unwrap_or_default()
        };

        Ok(InstallPlan {
            version,
            folder,
            up_to_date,
            installer,
            installer_refused: installer && !self.allow_installers,
            downloads,
            links,
            shortcuts: dependency
                .shortcuts
                .iter()
                .map(|shortcut| shortcut.name.clone())
                .collect(),
            removed,
        })
    }

    async fn planned_download(
        &self,
        dependency: &Dependency,
        spec: &FileSpec,
        version: &str,
    ) -> Result<PlannedDownload> {
        let selection = !dependency.is_url() && is_selection(&spec.input);
        let outputs = if selection {
            Vec::new()
        } else {
            outputs(spec, version)
        };
        let (source, size) = match &dependency.source {
            _ if selection => (spec.input.clone(), None),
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
                let size = url_source::content_length(self.github.http(), &url).await;
                (url, size)
            }
        };
        Ok(PlannedDownload {
            source,
            size,
            outputs,
            selection,
        })
    }
}

/// What one file spec puts in the dependency folder, relative to it, as the lockfile records it.
fn outputs(spec: &FileSpec, version: &str) -> Vec<String> {
    match &spec.output {
        FileTarget::Rename(output) => vec![replace_version(output, version)],
        _ => spec
            .output
            .extraction_pairs()
            .unwrap_or_default()
            .into_iter()
            .map(|(_, to)| replace_version(&to, version))
            .collect(),
    }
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
            .plan_install(dependency, &InstallOptions::default())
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
        assert_eq!(plan.folder, dir.path().join("vendor").join("tool"));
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
                show_outdated_only: false,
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
