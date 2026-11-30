//! `install` - resolve a version, refresh the dependency folder, update config and lockfile.
//!
//! An install is split into three stages so `sync` can overlap the slow one across
//! dependencies:
//!
//! 1. [`Session::prepare`] - decide the version and whether anything is stale. Read-only.
//! 2. [`clear_previous`] then [`download`] - delete what the last install left, then fetch and
//!    extract into the dependency folder, reporting to the
//!    dependency's own progress line as it goes. Owns everything it needs, so it can run on
//!    its own task.
//! 3. [`Session::commit`] - update the config, write the lockfile, settle the line. Ordered.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::archive;
use crate::bin_links;
use crate::error::{Result, VendorError};
use crate::fsx::{self, anchor, delete_file_and_empty_folders, join_normalized, stream_to_file};
use crate::github::GitHubClient;
use crate::installer::{self, Installed};
use crate::lockfile::{
    LockFiles, VendorLock, config_files_to_lock_files, delete_root, flat_files, literal_outputs,
    mark_pending, previous_from, read_entry, retire_folder_entry, save_path, saved_folder,
    write_lockfile,
};
use crate::model::{
    Dependency, FileSpec, FileTarget, RawDependency, Repository, Source, files_config_value,
    flatten_files,
};
use crate::ops::expand::{Fetched, Planned, download_selected};
use crate::ops::{Change, OpResult, Session};
use crate::progress;
use crate::remote_zip;
use crate::selection::is_selection;
use crate::template::{is_release_path, replace_version, strip_release_prefix};
use crate::ui;
use crate::url_source::{self, UrlSource};

/// How an install should behave.
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    /// Resolve the latest version rather than trusting the configured one.
    pub should_update: bool,
    /// Reinstall even when the lockfile says everything is in place.
    pub force: bool,
    /// Install this exact version.
    pub new_version: Option<String>,
    /// What to do once the dependency is known to be stale.
    pub mode: Mode,
}

/// What a run does with a dependency it finds stale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// Download and install it.
    #[default]
    Install,
    /// Report that it is outdated, and change nothing.
    Outdated,
    /// Write the new version to the config, and download and install nothing.
    ConfigOnly,
}

/// A dependency with its version decided and its staleness known.
///
/// Fully owned, so the download stage can be moved onto a task.
#[derive(Debug)]
pub struct Prepared {
    pub dependency: Dependency,
    pub options: InstallOptions,
    pub folder: PathBuf,
    pub lockfile_path: PathBuf,
    config_path: PathBuf,
    /// The `savePath` the lock entry records, with `singleLockfile` only.
    save_path: Option<String>,
    /// The config that owns the lock entry, recorded when the lockfile lies outside its folder.
    owner: Option<String>,
    /// Whether the config may write outside its own folder: it is the user's own, or
    /// `--allow-installers` vouches for it.
    trusted: bool,
    pub version: String,
    pub needs_update: bool,
    /// The dependency's lock entry as it stood before this run, read before any download so a
    /// concurrent commit to a shared lockfile cannot hide it from the cleanup.
    pub previous: Option<VendorLock>,
    /// This dependency's line in the display. Shared because the download stage runs on its
    /// own task while `commit` waits to settle the same line.
    pub progress: Arc<progress::Dependency>,
    /// For an installer that may not run, the config that asked for it.
    pub refused_installer: Option<String>,
    /// Where an installer is downloaded, outside the dependency folder. Set by [`download`] and
    /// deleted once `commit` has run it.
    pub staging: Option<tempfile::TempDir>,
    /// What the dependency's folders and patterns select. Set by [`Session::expand`].
    pub plan: Option<Planned>,
    /// Why the install cannot go ahead, found before anything was written.
    pub blocked: Option<VendorError>,
}

impl Prepared {
    /// Whether the download stage has any work to do.
    #[must_use]
    pub const fn has_work(&self) -> bool {
        self.needs_update && matches!(self.options.mode, Mode::Install)
    }

    /// Checks everything that can stop the install before any file is removed or written.
    ///
    /// `sync` runs this for every dependency before clearing any, so one entry's mistake never
    /// leaves another's files deleted.
    ///
    /// # Errors
    ///
    /// Returns why the install cannot go ahead: a folder or pattern that selects nothing, an
    /// installer this config may not run, a link that would replace an installed file, or a
    /// link name someone else's file holds.
    pub async fn preflight(&mut self) -> Result<()> {
        if !self.has_work() {
            return Ok(());
        }
        let checked = self.check().await;
        checked.map_err(|error| blame(&self.progress, error))
    }

    async fn check(&mut self) -> Result<()> {
        let dependency = &self.dependency;
        if let Some(error) = self.blocked.take() {
            return Err(error);
        }
        if let Some(path) = &self.refused_installer {
            return Err(VendorError::InstallersNotAllowed {
                name: dependency.name.clone(),
                path: path.clone(),
            });
        }
        if dependency.installer.is_some() {
            return Ok(());
        }
        if let Some(path) = self.outside_project() {
            return Err(VendorError::OutsideProject {
                name: dependency.name.clone(),
                path,
                config: self.config_path.display().to_string(),
            });
        }
        // Validation sees only literal outputs. A folder or pattern's are known once expanded.
        if let Some(plan) = &self.plan {
            bin_links::check(&dependency.name, &dependency.bin, &flat_files(&plan.files))?;
        }
        let owned = self
            .previous
            .as_ref()
            .map(|previous| previous.bin.as_slice())
            .unwrap_or_default();
        bin_links::check_free(&dependency.name, &self.folder, &dependency.links(), owned).await
    }

    /// The folders the install writes to or clears: its own, and the last install's.
    pub(crate) fn folders(&self) -> Vec<PathBuf> {
        let lock_dir = self
            .lockfile_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let previous = self
            .previous
            .as_ref()
            .and_then(|previous| saved_folder(lock_dir, previous));
        std::iter::once(self.folder.clone())
            .chain(previous)
            .collect()
    }

    /// The folder of the config this dependency comes from.
    fn project(&self) -> &Path {
        self.config_path.parent().unwrap_or_else(|| Path::new("."))
    }

    /// The first place an untrusted config would write outside its own folder: the dependency
    /// folder, the lockfile, or one of the files.
    fn outside_project(&self) -> Option<PathBuf> {
        if self.trusted {
            return None;
        }
        let files = lock_files(false, self.plan.as_ref(), &self.dependency, &self.version);
        std::iter::once(self.folder.clone())
            .chain(std::iter::once(self.lockfile_path.clone()))
            .chain(
                flat_files(&files)
                    .iter()
                    .map(|file| anchor(&self.folder, file)),
            )
            .find(|path| !path.starts_with(self.project()))
    }

    /// The lock entry of an install that has started writing `files` and not finished.
    fn pending_entry(&self, files: LockFiles) -> VendorLock {
        let dependency = &self.dependency;
        VendorLock {
            repository: (!dependency.is_url()).then(|| dependency.repository.clone()),
            url: dependency.is_url().then(|| dependency.repository.clone()),
            version: self.version.clone(),
            files,
            save_path: self.save_path.clone(),
            config: self.owner.clone(),
            pending: true,
            ..VendorLock::default()
        }
    }
}

impl Session {
    /// Installs (or refreshes) a single dependency.
    ///
    /// Returns the version installed when `should_update` is set, so `sync` can build its
    /// pull-request summary; `None` otherwise or when nothing was done.
    ///
    /// # Errors
    ///
    /// Returns whichever [`VendorError`](crate::VendorError) the version lookup, the downloads,
    /// the archive extraction or the config/lockfile write produced.
    pub async fn install(&mut self, dependency: Dependency, options: InstallOptions) -> OpResult {
        let _held = match options.mode {
            Mode::Outdated => None,
            _ => Some(self.workspace.lock().await?),
        };
        self.progress.begin(1);
        let progress = Arc::new(
            self.progress
                .dependency(&dependency.name)
                .linked_to(&dependency.link()),
        );
        progress.status("resolving version");
        let mut dependency = dependency;
        let decided = match self.decide_version(&dependency, &options).await {
            Ok(version) => self
                .attach_values(&mut dependency, &version)
                .await
                .map(|()| version),
            Err(error) => Err(error),
        };
        let version = match decided {
            Ok(version) => version,
            // Reported as this dependency's failure rather than handed straight out by `?`. The
            // version lookup is the first request an install makes and the one a bad token trips
            // first, and left to `?` it settled no row and wrote no line - so a piped run ended
            // with an error naming nothing.
            Err(error) => {
                let error = blame(&progress, error);
                self.progress.end();
                return Err(error);
            }
        };
        let prepared = self
            .prepare(dependency, options, version, Arc::clone(&progress))
            .await;
        self.progress.summary("installing");

        // An install that is already up to date gets no worker row, as in `sync`.
        self.progress.reserve_rows(usize::from(prepared.has_work()));

        // The two stages below report their own failures, so there is nothing to add here.
        let mut prepared = prepared;
        self.expand(&mut prepared).await;
        let cleared = match prepared.preflight().await {
            Ok(()) => clear_previous(&mut prepared).await,
            Err(error) => Err(error),
        };
        let outcome = match cleared {
            Ok(()) => download(Arc::clone(&self.github), prepared).await,
            Err(error) => Err(error),
        };
        let outcome = match outcome {
            Ok(prepared) => self.commit(prepared).await,
            Err(error) => Err(error),
        };
        // Closed here rather than left to `Reporter`'s `Drop`, which drains the held lines only
        // once the session goes - by which point `main` has printed `ERROR:` and the outcome row
        // would land underneath the error it belongs above.
        self.progress.end();
        outcome
    }

    /// Picks the version to install: the explicit one, the configured one, or a fresh lookup.
    ///
    /// # Errors
    ///
    /// Returns whatever the release or commit lookup produced when one was needed.
    pub async fn decide_version(
        &self,
        dependency: &Dependency,
        options: &InstallOptions,
    ) -> Result<String> {
        let mut candidate = options.new_version.clone().filter(|v| !v.is_empty());
        if !(options.should_update || candidate.is_some()) {
            candidate.clone_from(&dependency.version);
        }
        match candidate.filter(|v| !v.is_empty()) {
            Some(version) => Ok(version),
            None => {
                self.resolve_new_version(dependency, options.mode == Mode::Outdated)
                    .await
            }
        }
    }

    /// Works out where the dependency lives and whether it is stale. Touches nothing.
    pub async fn prepare(
        &self,
        dependency: Dependency,
        options: InstallOptions,
        version: String,
        progress: Arc<progress::Dependency>,
    ) -> Prepared {
        let folder = self
            .workspace
            .dependency_folder(dependency.folder_key(), &dependency.name);
        let lockfile_path = self.workspace.lockfile_path(&folder);
        let locked = read_entry(&dependency.name, &lockfile_path).await;
        // A config-only bump compares against the config alone, since the lockfile may belong
        // to another machine.
        let needs_update = if options.mode == Mode::ConfigOnly {
            self.entry_change(&dependency, &version).any()
        } else {
            options.force
                || (options.mode != Mode::Outdated
                    && self.entry_change(&dependency, &version).any())
                || self.needs_update(
                    &dependency,
                    locked.as_ref(),
                    &lockfile_path,
                    &folder,
                    &version,
                )
        };
        let previous = previous_from(
            locked,
            &dependency.name,
            &folder,
            &lockfile_path,
            self.workspace.config.single_lockfile.is_some(),
        )
        .await;
        let refused_installer = (dependency.installer.is_some() && !self.allow_installers)
            .then(|| self.workspace.file.display_path());
        let config_path = self.workspace.file.settings.path.clone();
        let lock_dir = lockfile_path.parent().unwrap_or_else(|| Path::new("."));
        let config_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
        let save_path = self
            .workspace
            .config
            .single_lockfile
            .is_some()
            .then(|| save_path(lock_dir, config_dir, &folder));
        let owner = (!lock_dir.starts_with(config_dir)).then(|| config_path.display().to_string());

        Prepared {
            dependency,
            options,
            folder,
            lockfile_path,
            config_path,
            save_path,
            owner,
            trusted: self.allow_installers,
            version,
            needs_update,
            previous,
            progress,
            refused_installer,
            staging: None,
            plan: None,
            blocked: None,
        }
    }

    /// Reports the outcome and makes it durable: log lines, config, lockfile.
    ///
    /// Everything here is ordered and sequential, which is what keeps `sync`'s output identical
    /// to the reference's even though the downloads overlapped.
    ///
    /// # Errors
    ///
    /// Returns a write error if the lockfile or the config file cannot be updated.
    pub async fn commit(&mut self, prepared: Prepared) -> OpResult {
        let Prepared {
            dependency,
            options,
            lockfile_path,
            config_path,
            version,
            needs_update,
            progress,
            folder,
            previous,
            staging,
            plan,
            save_path,
            owner,
            ..
        } = prepared;

        if options.mode == Mode::Outdated {
            self.report_outdated(&dependency, &version, needs_update, &progress)
                .await;
            return Ok(None);
        }

        if !needs_update {
            progress.up_to_date();
            return Ok(None);
        }

        if options.mode == Mode::ConfigOnly {
            return self.record_only(&dependency, version, &progress).await;
        }

        // Installers run here, one at a time in config order, while later downloads go on.
        // Two installers at once fight over the Windows Installer lock, and a UAC prompt is
        // easier to answer when it is the only one.
        let installed = if let Some(staging) = staging {
            progress.committing("running installer");
            Some(
                run_installer(
                    &dependency,
                    &version,
                    options.force,
                    &self.workspace,
                    staging.path(),
                    previous.as_ref(),
                    &progress,
                )
                .await
                .map_err(|error| blame(&progress, error))?,
            )
        } else {
            None
        };

        // The lock entry is written last because it marks the install complete.
        let old_version = dependency.version.clone();
        progress.committing("updating config");
        self.record(&dependency, &version)
            .await
            .map_err(|error| blame(&progress, error))?;

        let files = lock_files(installed.is_some(), plan.as_ref(), &dependency, &version);
        let shortcuts = settle(
            &dependency,
            &config_path,
            &folder,
            &files,
            installed.is_some(),
        )
        .map_err(|error| blame(&progress, error))?;
        progress.committing("writing lockfile");
        let single_lock = save_path.is_some();
        write_lockfile(
            &dependency.name,
            VendorLock {
                repository: (!dependency.is_url()).then(|| dependency.repository.clone()),
                url: dependency.is_url().then(|| dependency.repository.clone()),
                version: version.clone(),
                files,
                blobs: plan.map(Planned::into_blobs).unwrap_or_default(),
                bin: link_files(&dependency, installed.is_some()),
                installed,
                save_path,
                config: owner,
                pending: false,
                values: found_values(&dependency),
                shortcut_targets: crate::shortcuts::targets(&dependency.shortcuts),
                shortcuts,
            },
            &lockfile_path,
        )
        .await
        .map_err(|error| blame(&progress, error))?;

        if single_lock {
            retire_folder_entry(&dependency.name, &folder, &lockfile_path).await;
        }

        if options.should_update {
            self.note_change(&dependency, &version).await;
            match old_version.as_deref() {
                Some(old) if old != version => progress.updated(old, &version),
                _ => progress.installed(&version),
            }
            return Ok(Some(version));
        }

        progress.installed(&version);
        Ok(None)
    }

    /// Prints the `outdated` line for a stale dependency, and settles the row quietly otherwise.
    async fn report_outdated(
        &mut self,
        dependency: &Dependency,
        version: &str,
        needs_update: bool,
        progress: &progress::Dependency,
    ) {
        if ui::json_mode() {
            if needs_update {
                self.note_change(dependency, version).await;
            }
            progress.finish_quietly();
            return;
        }
        // An unversioned `url` dependency has nothing newer to offer.
        if needs_update && !(version.is_empty() && dependency.is_url()) {
            let release = self.release_of(dependency, version).await;
            progress.finish_with_line(outdated_line(dependency, version, release.as_ref()));
        } else {
            progress.finish_quietly();
        }
    }

    /// Writes `version` to the config entry, and touches no files or lockfile.
    async fn record_only(
        &mut self,
        dependency: &Dependency,
        version: String,
        progress: &progress::Dependency,
    ) -> OpResult {
        progress.committing("updating config");
        self.record(dependency, &version)
            .await
            .map_err(|error| blame(progress, error))?;
        self.note_change(dependency, &version).await;
        match dependency.version.as_deref() {
            Some(old) if old != version => progress.updated(old, &version),
            _ => progress.installed(&version),
        }
        Ok(Some(version))
    }

    /// Records that `dependency` moves to `version`, for `--json`. Does nothing outside it, or
    /// when the version stays the same.
    async fn note_change(&mut self, dependency: &Dependency, version: &str) {
        if !ui::json_mode() || version.is_empty() || dependency.version.as_deref() == Some(version)
        {
            return;
        }
        let release = self.release_of(dependency, version).await;
        self.changes.push(Change {
            name: dependency.name.clone(),
            source: dependency.repository.clone(),
            from: dependency.version.clone().filter(|v| !v.is_empty()),
            to: version.to_owned(),
            release_url: release.as_ref().map(|release| release.url.clone()),
            published_at: release.and_then(|release| release.date),
        });
    }

    /// The GitHub release `version` came from, for `outdated` to link and date. `None` for a
    /// `url` dependency or one tracking a file's commits.
    ///
    /// The lookup that found `version` cached the release, so this asks GitHub nothing.
    async fn release_of(&self, dependency: &Dependency, version: &str) -> Option<ReleaseLink> {
        let Source::GitHub(repo) = &dependency.source else {
            return None;
        };
        if !matches!(dependency.hash_version_target(), Ok(None)) {
            return None;
        }
        let release = self
            .github
            .latest_release(repo, dependency.release_regex.as_deref())
            .await
            .ok()
            .filter(|release| release.tag_name == version)?;
        Some(ReleaseLink {
            url: release.html_url.to_string(),
            published: release.published_at.map(|at| at.timestamp()),
            date: release.published_at.map(|at| at.to_rfc3339()),
        })
    }

    /// What installing `dependency` at `version` would change about its config entry.
    pub(crate) fn entry_change(&self, dependency: &Dependency, version: &str) -> EntryChange {
        let Some(configured) = self.workspace.dependencies.get(&dependency.name) else {
            return EntryChange::New;
        };
        let url = dependency.is_url();
        EntryChange::Existing {
            // An existing URL stays as written. A missing one is filled so `sync` finds it again.
            repository: !url && configured.repository.is_none(),
            files: configured.files.as_deref() != Some(dependency.files.as_slice()),
            // An unversioned `url` dependency installs at "", which is not worth writing down.
            version: configured.version.as_deref() != Some(version) && !(url && version.is_empty()),
        }
    }

    /// Saves what this install changed about the dependency's config entry, if anything.
    ///
    /// Registering a new dependency is a deliberate divergence: the reference crashes here
    /// because it never inserts the entry the `install` command was asked to create.
    ///
    /// The in-memory entry follows the file, so a later install of the same name in one run
    /// compares against what was saved.
    async fn record(&mut self, dependency: &Dependency, version: &str) -> Result<()> {
        let change = self.entry_change(dependency, version);
        if !change.any() {
            return Ok(());
        }
        let name = &dependency.name;
        // Edited on a copy, so a failed edit leaves the loaded document untouched.
        let mut document = self.workspace.file.document.clone();
        match change {
            EntryChange::New => {
                document.upsert_dependency(name, &self.written(new_entry(dependency, version)))?;
            }
            EntryChange::Existing {
                repository,
                files,
                version: version_changed,
            } => {
                if repository {
                    document.set_dependency_value(name, "repository", &dependency.repository)?;
                }
                if files {
                    let url = dependency
                        .is_url()
                        .then_some(dependency.repository.as_str());
                    let files = files_config_value(&dependency.files, url);
                    document.set_dependency_value(name, "files", &files)?;
                }
                if version_changed {
                    document.set_dependency_version(name, version)?;
                }
            }
        }
        self.workspace.file.document = document;
        let entry = self
            .workspace
            .dependencies
            .entry(dependency.name.clone())
            .or_insert_with(|| new_entry(dependency, version));
        if !(dependency.is_url() && version.is_empty()) {
            entry.version = Some(version.to_owned());
        }
        entry.files = Some(dependency.files.clone());
        if !dependency.is_url() {
            entry
                .repository
                .get_or_insert_with(|| dependency.repository.clone());
        }
        self.workspace.file.write().await
    }

    /// `entry` without the values the `default` block supplies, which `load` folds back in.
    fn written(&self, mut entry: RawDependency) -> RawDependency {
        entry.strip_defaults(&self.workspace.defaults);
        entry
    }
}

/// What an install changes about a dependency's config entry.
#[derive(Debug)]
pub(crate) enum EntryChange {
    /// The config does not list the dependency yet.
    New,
    /// Which keys of the existing entry differ from the install.
    Existing {
        repository: bool,
        files: bool,
        version: bool,
    },
}

impl EntryChange {
    pub(crate) const fn any(&self) -> bool {
        match *self {
            Self::New => true,
            Self::Existing {
                repository,
                files,
                version,
            } => repository || files || version,
        }
    }
}

/// The config entry for a dependency the config does not list yet.
fn new_entry(dependency: &Dependency, version: &str) -> RawDependency {
    let entry = RawDependency {
        version: Some(version.to_owned()),
        files: Some(dependency.files.clone()),
        bin: (!dependency.bin.is_empty()).then(|| dependency.bin.clone()),
        hash_version_file: dependency.hash_version_file.clone(),
        vendor_folder: dependency.vendor_folder.clone(),
        release_regex: dependency.release_regex.clone(),
        locked: dependency.locked.then_some(true),
        shortcut: dependency.shortcut.clone(),
        install: if dependency.fonts {
            Some(serde_json::Value::String("font".to_owned()))
        } else {
            dependency
                .installer
                .as_ref()
                .map(installer::InstallerOptions::as_key)
        },
        alias: (!dependency.aliases.is_empty())
            .then(|| crate::model::Aliases(dependency.aliases.clone())),
        ..RawDependency::default()
    };
    match &dependency.source {
        Source::GitHub(_) => RawDependency {
            repository: Some(dependency.repository.clone()),
            ..entry
        },
        Source::Url(source) => RawDependency {
            version: entry.version.filter(|v| !v.is_empty()),
            url: Some(source.url.clone()),
            latest: crate::model::Latest::of(source),
            ..entry
        },
    }
}

/// One line of `vendor outdated` output.
fn outdated_line(
    dependency: &Dependency,
    new_version: &str,
    release: Option<&ReleaseLink>,
) -> String {
    let name = ui::link(&dependency.name, &dependency.link());
    let linked = |text: &str| {
        release.map_or_else(|| text.to_owned(), |release| ui::link(text, &release.url))
    };
    let age = release
        .and_then(|release| release.published)
        .map(|published| format!(" {}", ui::dim(&format!("({})", ui::ago(published)))))
        .unwrap_or_default();
    match dependency.version.as_deref() {
        Some(old) if old != new_version => format!(
            "{name} {} -> {}{age}",
            ui::red(old),
            linked(&ui::green(new_version))
        ),
        _ => format!("{name} {}{age}", linked(new_version)),
    }
}

/// Where `outdated` points for a newer GitHub release, and when it was published.
struct ReleaseLink {
    url: String,
    /// Unix seconds.
    published: Option<i64>,
    /// RFC 3339.
    date: Option<String>,
}

/// The link files `bin` writes for `dependency`, relative to its folder. An installer keeps none.
fn link_files(dependency: &Dependency, installer: bool) -> Vec<String> {
    if installer {
        return Vec::new();
    }
    dependency
        .links()
        .into_iter()
        .map(|link| link.file)
        .collect()
}

/// Fetches everything a prepared dependency needs, returning it with its pending log lines.
///
/// Deliberately a free function taking an `Arc`: it borrows nothing from the session, so `sync`
/// can run one of these per dependency on its own task while committing earlier ones.
///
/// # Errors
///
/// Returns whatever the downloads, the archive extraction or the pruning of the previous
/// install produced.
pub async fn download(github: Arc<GitHubClient>, mut prepared: Prepared) -> Result<Prepared> {
    if !prepared.has_work() {
        return Ok(prepared);
    }
    if prepared.dependency.installer.is_some() {
        match tempfile::Builder::new()
            .prefix("vendorfiles-installer-")
            .tempdir()
        {
            Ok(staging) => {
                prepared.progress.stage_downloads();
                prepared.staging = Some(staging);
            }
            Err(error) => return Err(blame(&prepared.progress, error.into())),
        }
    }
    if let Err(error) = fetch_all(&github, &prepared).await {
        return Err(blame(&prepared.progress, error));
    }
    // Links go last, once the files they run are in place.
    if prepared.dependency.installer.is_none() {
        let dependency = &prepared.dependency;
        match bin_links::create(&dependency.name, &prepared.folder, &dependency.links()).await {
            Ok(written) => record(&prepared.progress, written.iter()),
            Err(error) => return Err(blame(&prepared.progress, error)),
        }
    }
    // Committing waits its turn behind earlier dependencies; there is nothing to animate in
    // the meantime, and the writes themselves are local and immediate.
    prepared.progress.waiting();
    Ok(prepared)
}

/// Deletes what the previous install left behind, per the lockfile.
///
/// Kept apart from [`download`] and run for every dependency *before* any download starts:
/// dependencies can swap folders, and a cleanup that ran inside a download task could delete a
/// file another task had already written into the folder it is clearing.
///
/// The lock entry is marked pending before any file goes, listing the files this install may
/// write as well, and `commit` writes the finished entry last. A run that stops anywhere in
/// between leaves a pending entry, so the next install reinstalls and clears all of it. A first
/// install gets a pending entry too, and an entry keeps the blobs of kept files only, so a file
/// cut short is never reused.
///
/// # Errors
///
/// Returns the error of the lockfile write, or of the first file that could not be deleted.
pub async fn clear_previous(prepared: &mut Prepared) -> Result<()> {
    if !prepared.has_work() {
        return Ok(());
    }
    prepared.progress.status("clearing previous install");
    // An installer's download never lands in the dependency folder, so it adds nothing to clear.
    let incoming = lock_files(
        prepared.dependency.installer.is_some(),
        prepared.plan.as_ref(),
        &prepared.dependency,
        &prepared.version,
    );
    if let Some(plan) = prepared.plan.as_mut()
        && !prepared.options.force
    {
        plan.reuse(
            prepared.previous.as_ref(),
            &prepared.folder,
            &prepared.lockfile_path,
        );
    }
    let kept = prepared
        .plan
        .as_ref()
        .map(Planned::kept_outputs)
        .unwrap_or_default();
    // The old shortcuts go with the old files, and the install writes the new ones.
    if let Some(previous) = prepared.previous.as_ref() {
        crate::shortcuts::remove(
            &prepared.dependency.name,
            &prepared.config_path,
            &previous.shortcuts,
        );
    }
    // Windows keeps a loaded font's file open, so the old fonts are unloaded before they go.
    // An install from before the ownership record falls back to where the lock says they are.
    if let Some(previous) = prepared.previous.as_ref() {
        let lock_dir = prepared
            .lockfile_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let folder = saved_folder(lock_dir, previous).unwrap_or_else(|| prepared.folder.clone());
        let fallback = if prepared.dependency.fonts {
            anchored(&folder, &previous.files)
        } else {
            Vec::new()
        };
        crate::fonts::unregister(&prepared.dependency.name, &prepared.config_path, &fallback);
    }
    let pending = prepared.pending_entry(incoming);
    let kept_sources = prepared
        .plan
        .as_ref()
        .map(Planned::kept_sources)
        .unwrap_or_default();
    let marked = mark_pending(
        &prepared.dependency.name,
        &prepared.lockfile_path,
        pending,
        &kept_sources,
    )
    .await;
    let cleared = match marked {
        Ok(()) => remove_previously_installed(prepared, &kept).await,
        Err(error) => Err(error),
    };
    cleared.map_err(|error| blame(&prepared.progress, error))
}

/// Fetches every file into the dependency folder.
///
/// Split out of [`download`] only so that a failure of any part of it is reported once, in one
/// place, against the right dependency.
async fn fetch_all(github: &GitHubClient, prepared: &Prepared) -> Result<()> {
    let folder = prepared
        .staging
        .as_ref()
        .map_or(prepared.folder.as_path(), tempfile::TempDir::path);
    tokio::fs::create_dir_all(folder).await?;

    download_all(
        github,
        &prepared.dependency,
        folder,
        &prepared.version,
        prepared.plan.as_ref(),
        &prepared.progress,
    )
    .await
}

/// Runs a dependency's downloaded installer from `staging` and reports what it installed.
///
/// `reinstall` runs the installer even when the release is already installed. `relaunch` is
/// `vendorConfig.relaunchPrograms`, which the entry's own `installer.relaunch` overrides.
async fn run_installer(
    dependency: &Dependency,
    version: &str,
    reinstall: bool,
    workspace: &crate::config::Workspace,
    staging: &Path,
    previous: Option<&VendorLock>,
    progress: &progress::Dependency,
) -> Result<Installed> {
    let Some(mut options) = dependency.installer.clone() else {
        unreachable!("only an installer dependency is staged");
    };
    options.relaunch = Some(
        options
            .relaunch
            .unwrap_or(workspace.config.relaunch_programs),
    );
    // Validation guarantees exactly one file.
    let file = flat_files(&config_files_to_lock_files(&dependency.files, version))
        .into_iter()
        .next()
        .ok_or_else(|| VendorError::InstallerNeedsOneFile {
            name: dependency.name.clone(),
            count: 0,
        })?;
    let path = anchor(staging, file.as_str());
    let name = dependency.name.clone();
    let release = version.to_owned();
    let previous = previous.and_then(|lock| lock.installed.clone());
    let outcome = crate::blocking(move || {
        installer::install(
            &name,
            &path,
            &release,
            reinstall,
            &options,
            previous.as_ref(),
        )
    })
    .await??;
    let config = workspace.file.settings.path.clone();
    let (dependency_name, recorded) = (dependency.name.clone(), outcome.clone());
    let owned =
        crate::blocking(move || installer::record(&config, &dependency_name, &recorded)).await??;
    let installed = &outcome.installed;
    let shown = installed.shown().unwrap_or(&dependency.name);
    let stays = if owned || !installed.is_tracked() {
        ""
    } else {
        ", and vendor did not install it, so `vendor uninstall` leaves it installed"
    };
    if !outcome.ran {
        progress.note(format!(
            "{shown} is already installed at this version, so its installer did not run{stays}"
        ));
        return Ok(outcome.installed);
    }
    let ran = match (&installed.display_name, &installed.package) {
        // A package names the manager that installed it.
        (Some(manager), Some(package)) if installed.kind == installer::InstallerKind::Package => {
            format!("Installed the {package} package with {manager}")
        }
        (Some(display), _) => format!("Ran the {} installer for {display}", installed.kind),
        (None, Some(package)) => format!("Installed the {package} package"),
        (None, None) => format!("Ran the {} installer", installed.kind),
    };
    progress.note(format!("{ran}{stays}"));
    if outcome.reboot {
        ui::warning(format!(
            "Restart Windows to finish installing {}",
            dependency.name
        ));
    }
    if outcome.installed.uninstall_key.is_none() && outcome.installed.package.is_none() {
        ui::warning(format!(
            "{} installed, but vendor could not find it in Apps & Features, so `vendor uninstall` \
             cannot remove it",
            dependency.name
        ));
    }
    Ok(outcome.installed)
}

/// Marks a dependency's row failed and hands the error straight back.
///
/// For the stages that have to report their own failures. `download` runs on its own task and
/// `commit` is handed the dependency by value, so in both cases the caller is left holding an
/// error with nothing in it to say which dependency it belonged to - `sync` awaits a
/// `Result<Prepared>` and, on the `Err` side, never learns the name. Reported here, the row is
/// settled and the plain line written while the name is still in scope.
fn blame(progress: &progress::Dependency, error: VendorError) -> VendorError {
    progress.failed(&error.brief());
    error
}

/// Deletes whatever the previous install left behind, per the lockfile.
///
/// With `singleLockfile` the entry records where it was installed, which may no longer be
/// `folder` (the dependency's `vendorFolder` changed); the old files are removed from there.
///
/// The lockfile never authorises a delete outside the folder it describes: a file it records
/// elsewhere goes only when the config declares it too. See [`delete_root`].
async fn remove_previously_installed(
    prepared: &Prepared,
    kept: &std::collections::HashSet<String>,
) -> Result<()> {
    let Some(locked) = prepared.previous.as_ref() else {
        return Ok(());
    };
    let folder = prepared.folder.as_path();
    let lock_dir = prepared
        .lockfile_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let Some(old_folder) = delete_root(
        lock_dir,
        locked,
        folder,
        prepared.project(),
        prepared.trusted,
    ) else {
        return Ok(());
    };
    let declared: std::collections::HashSet<PathBuf> =
        literal_outputs(&prepared.dependency.files, &prepared.version)
            .iter()
            .map(|file| anchor(folder, file))
            .collect();
    for file in locked.outputs() {
        // A file the new install would download unchanged stays where it is.
        if kept.contains(&file) {
            continue;
        }
        let path = anchor(&old_folder, file.as_str());
        if !path.starts_with(&old_folder) && !declared.contains(&path) {
            continue;
        }
        // `symlink_metadata`, so a link whose target is gone is still removed.
        if tokio::fs::symlink_metadata(&path).await.is_err() {
            continue;
        }
        // The running binary cannot be deleted while it runs - on Windows the attempt fails
        // outright - and it does not need to be: the download that follows replaces it in place.
        if fsx::is_running_executable(&path) {
            continue;
        }
        delete_file_and_empty_folders(&old_folder, &file).await?;
    }
    if old_folder != folder {
        // Best-effort: only removes the abandoned folder when nothing else is in it.
        let _ = tokio::fs::remove_dir(&old_folder).await;
    }
    Ok(())
}

/// Downloads every declared file.
///
/// Files download concurrently, and every file gets its own bar for as long as it is in flight.
async fn download_all(
    github: &GitHubClient,
    dependency: &Dependency,
    folder: &Path,
    version: &str,
    plan: Option<&Planned>,
    progress: &progress::Dependency,
) -> Result<()> {
    let repo = match &dependency.source {
        Source::GitHub(repo) => repo,
        Source::Url(source) => {
            return download_urls(
                github.http(),
                dependency,
                source,
                folder,
                version,
                plan,
                progress,
            )
            .await;
        }
    };
    match download_each(github, dependency, repo, folder, version, plan, progress).await {
        Ok(()) => Ok(()),
        Err(error) => Err(explain_absence(github, dependency, repo, error).await),
    }
}

/// Reports a `404` as the missing repository it may actually be.
///
/// A missing repository and a missing file are the same answer from GitHub, so telling them
/// apart takes another question, and it is only worth asking once something has already failed.
/// The error is handed back untouched unless the repository is definitively not there.
async fn explain_absence(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    error: VendorError,
) -> VendorError {
    let cause = match &error {
        VendorError::FileDownloadFailed { source, .. } => source.as_ref(),
        other => other,
    };
    if !matches!(cause, VendorError::RequestFailed { status: 404, .. }) {
        return error;
    }
    if github.repository_exists(repo).await == Some(false) {
        return VendorError::RepositoryNotFound {
            repository: dependency.repository.clone(),
        };
    }
    error
}

/// Downloads a GitHub dependency's files: repository files first, then release assets.
async fn download_each(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    folder: &Path,
    version: &str,
    plan: Option<&Planned>,
    progress: &progress::Dependency,
) -> Result<()> {
    let (release_files, repo_files): (Vec<FileSpec>, Vec<FileSpec>) =
        flatten_files(&dependency.files)
            .into_iter()
            .filter(|spec| !is_selection(&spec.input))
            .partition(|spec| is_release_path(&spec.input));

    if !repo_files.is_empty() {
        progress.status(format!("downloading {} file(s)", repo_files.len()));
        let saved = futures_util::future::try_join_all(repo_files.iter().map(|spec| {
            download_repo_file(github, dependency, repo, folder, version, spec, progress)
        }))
        .await?;
        record(progress, saved.iter());
    }

    if !release_files.is_empty() {
        progress.status(format!(
            "downloading {} release asset(s)",
            release_files.len()
        ));
        let saved = futures_util::future::try_join_all(release_files.iter().map(|spec| async {
            match listed(plan, spec) {
                Some((fetched, pairs)) => fetched.place(&pairs, version, folder, progress).await,
                None => {
                    download_release_file(github, dependency, repo, folder, version, spec, progress)
                        .await
                }
            }
        }))
        .await?;
        record(progress, saved.iter().flatten());
    }

    if let Some(plan) = plan {
        let saved = download_selected(github, dependency, repo, plan, folder, progress).await?;
        record(progress, saved.iter());
    }

    Ok(())
}

/// The archive expansion already downloaded for `spec`, with the members to take from it.
fn listed<'a>(
    plan: Option<&'a Planned>,
    spec: &FileSpec,
) -> Option<(&'a Fetched, Vec<(String, String)>)> {
    let plan = plan?;
    let fetched = plan.archive(&spec.input)?;
    let pairs = plan.files.get(&spec.input)?.extraction_pairs()?;
    Some((fetched, pairs))
}

/// Notes every destination a batch produced, in declaration order.
///
/// The transfers finish in whatever order the network decides; ordering the record here is what
/// keeps piped output identical from run to run.
fn record<'a>(progress: &progress::Dependency, saved: impl Iterator<Item = &'a PathBuf>) {
    for path in saved {
        progress.saved(path);
    }
}

/// Downloads one file from the repository tree at `version`.
async fn download_repo_file(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    folder: &Path,
    version: &str,
    spec: &FileSpec,
    progress: &progress::Dependency,
) -> Result<PathBuf> {
    let FileTarget::Rename(output) = &spec.output else {
        let rendered = serde_json::to_string(&(&spec.input, &spec.output))
            .unwrap_or_else(|_| spec.input.clone());
        return Err(VendorError::NonStringOutputWithoutRelease(rendered));
    };

    let response = github
        .download_file(repo, &spec.input, Some(version))
        .await
        .map_err(|source| VendorError::FileDownloadFailed {
            file: spec.input.clone(),
            repository: dependency.repository.clone(),
            version: version.to_owned(),
            source: Box::new(source),
        })?;

    let save_path = anchor(folder, output.as_str());
    save(response, &save_path, progress).await?;
    Ok(save_path)
}

/// Downloads one release asset, extracting it when the target names archive members.
async fn download_release_file(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    folder: &Path,
    version: &str,
    spec: &FileSpec,
    progress: &progress::Dependency,
) -> Result<Vec<PathBuf>> {
    let asset = strip_release_prefix(&replace_version(&spec.input, version));
    let asset = github
        .release_asset_name(repo, &asset, version, dependency.release_regex.as_deref())
        .await?;

    let Some(pairs) = spec.output.extraction_pairs() else {
        let FileTarget::Rename(output) = &spec.output else {
            unreachable!("extraction_pairs returns None only for Rename");
        };
        // The asset itself is the file, so all of it is wanted.
        let (response, digest) = fetch_asset(github, dependency, repo, &asset, version).await?;
        let save_path = anchor(folder, replace_version(output, version).as_str());
        save(response, &save_path, progress).await?;
        if let Some(digest) = &digest
            && let Err(error) = url_source::verify(&save_path, digest, &asset).await
        {
            let _ = tokio::fs::remove_file(&save_path).await;
            return Err(error);
        }
        return Ok(vec![save_path]);
    };

    // Only the declared members come out. An asset that ships every platform's binary, or a
    // manual nobody asked for, costs neither the disk to unpack it nor - for a tar stream - the
    // CPU to decompress past the last file wanted.
    let wanted: Vec<String> = pairs
        .iter()
        .map(|(from, _)| replace_version(from, version))
        .collect();

    let temp = tempfile::Builder::new()
        .prefix("vendorfiles-")
        .tempdir()
        .map_err(VendorError::from)?;
    let extracted = temp.path().join("extracted");

    if !read_remotely(
        github, dependency, repo, &asset, version, &wanted, &extracted, progress,
    )
    .await
    {
        download_and_extract(
            github,
            dependency,
            repo,
            &asset,
            version,
            &wanted,
            temp.path(),
            progress,
        )
        .await?;
    }

    place_members(&extracted, &pairs, version, folder).await
}

/// Moves extracted archive members into the dependency folder, in declaration order.
pub(super) async fn place_members(
    extracted: &Path,
    pairs: &[(String, String)],
    version: &str,
    folder: &Path,
) -> Result<Vec<PathBuf>> {
    let placed: std::collections::HashMap<String, String> = pairs
        .iter()
        .map(|(from, to)| {
            (
                relative(&replace_version(from, version)),
                relative(&replace_version(to, version)),
            )
        })
        .collect();
    // Every member must resolve inside the extraction, checked before anything moves. A link,
    // or a folder on the way that is one, could otherwise copy a host file into the vendor folder.
    let root = tokio::fs::canonicalize(extracted).await.ok();
    let mut moves = Vec::with_capacity(pairs.len());
    for (from, to) in pairs {
        let source = join_normalized(extracted, &[replace_version(from, version).as_str()]);
        let destination = anchor(folder, replace_version(to, version).as_str());
        if let (Some(root), Ok(real)) = (&root, tokio::fs::canonicalize(&source).await)
            && !real.starts_with(root)
        {
            return Err(VendorError::MoveFailed {
                from: source.display().to_string(),
                to: destination.display().to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "it resolves outside the extracted archive",
                ),
            });
        }
        let is_link = tokio::fs::symlink_metadata(&source)
            .await
            .is_ok_and(|meta| meta.file_type().is_symlink());
        let keep_link = is_link && keeps_its_target(&source, &placed, from, to, version).await;
        moves.push((source, destination, is_link && !keep_link, keep_link));
    }
    // A link that cannot keep its target is copied as that file, while the file is still here.
    moves.sort_by_key(|(_, _, copied, _)| !copied);
    let mut saved = Vec::with_capacity(moves.len());
    for (source, destination, _, keep_link) in moves {
        move_extracted(&source, &destination, keep_link).await?;
        saved.push(destination);
    }
    Ok(saved)
}

/// A relative path with `/` separators and no `.` or empty segments.
fn relative(path: &str) -> String {
    path.split(['/', '\\'])
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether the symlink at `source` still points at its own target once moved from `from` to
/// `to`: true when its relative target is placed where the link expects it, as a folder keeps it.
async fn keeps_its_target(
    source: &Path,
    placed: &std::collections::HashMap<String, String>,
    from: &str,
    to: &str,
    version: &str,
) -> bool {
    let Ok(target) = tokio::fs::read_link(source).await else {
        return false;
    };
    let Some(target) = target
        .to_str()
        .filter(|target| !Path::new(target).is_absolute())
    else {
        return false;
    };
    let beside = |path: &str| {
        let path = relative(&replace_version(path, version));
        let parent = path
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent)
            .to_owned();
        resolve(&parent, target)
    };
    match (beside(from), beside(to)) {
        (Some(from), Some(to)) => placed.get(&from) == Some(&to),
        _ => false,
    }
}

/// `target` read from inside `folder`, or `None` when it climbs out of the root.
fn resolve(folder: &str, target: &str) -> Option<String> {
    let mut segments: Vec<&str> = folder.split('/').filter(|s| !s.is_empty()).collect();
    for segment in target.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            _ => segments.push(segment),
        }
    }
    Some(segments.join("/"))
}

/// Streams a response to `path` with its own bar.
pub(super) async fn save(
    response: reqwest::Response,
    path: &Path,
    progress: &progress::Dependency,
) -> Result<()> {
    let transfer = progress.transfer(response.content_length());
    stream_to_file(response, path, Some(&transfer)).await
}

/// Downloads every file of a `url` dependency, all at once.
///
/// The GitHub token is never involved: `http` is the plain client.
async fn download_urls(
    http: &reqwest::Client,
    dependency: &Dependency,
    source: &UrlSource,
    folder: &Path,
    version: &str,
    plan: Option<&Planned>,
    progress: &progress::Dependency,
) -> Result<()> {
    let specs = flatten_files(&dependency.files);
    for spec in &specs {
        let url = source.download_url(&spec.input, version);
        let verified = source.checksum().is_some() && source.is_url_download(&spec.input, version);
        if !verified && url.to_ascii_lowercase().starts_with("http://") {
            ui::warning(format!(
                "{url} is plain http with no published checksum, so nothing checks what it serves"
            ));
        }
    }
    progress.status(format!("downloading {} file(s)", specs.len()));
    let saved = futures_util::future::try_join_all(specs.iter().map(|spec| async {
        match listed(plan, spec) {
            Some((fetched, pairs)) => fetched.place(&pairs, version, folder, progress).await,
            None => {
                download_url_file(http, dependency, source, folder, version, spec, progress).await
            }
        }
    }))
    .await?;
    record(progress, saved.iter().flatten());
    Ok(())
}

/// The files an install records: none for an installer, else what it planned or declared.
fn lock_files(
    installed: bool,
    plan: Option<&Planned>,
    dependency: &Dependency,
    version: &str,
) -> LockFiles {
    match plan {
        _ if installed => LockFiles::new(),
        Some(plan) => plan.files.clone(),
        None => config_files_to_lock_files(&dependency.files, version),
    }
}

/// Makes a dependency's files usable once they are in place: fonts are registered, and menu
/// shortcuts written. Returns the shortcuts' paths. An installer makes its own shortcuts.
fn settle(
    dependency: &Dependency,
    config_path: &Path,
    folder: &Path,
    files: &LockFiles,
    installer: bool,
) -> Result<Vec<String>> {
    if dependency.fonts {
        crate::fonts::register(
            &dependency.name,
            config_path,
            folder,
            &anchored(folder, files),
        )?;
    }
    if installer {
        return Ok(Vec::new());
    }
    crate::shortcuts::write(&dependency.name, config_path, folder, &dependency.shortcuts)
}

/// The files of `files`, each anchored at `folder`.
fn anchored(folder: &Path, files: &LockFiles) -> Vec<PathBuf> {
    flat_files(files)
        .iter()
        .map(|file| anchor(folder, file))
        .collect()
}

/// The values a `url` dependency's lookup found, which its lock entry keeps.
fn found_values(dependency: &Dependency) -> indexmap::IndexMap<String, String> {
    match &dependency.source {
        Source::Url(source) => source.values.clone(),
        Source::GitHub(_) => indexmap::IndexMap::new(),
    }
}

/// Downloads one file of a `url` dependency, extracting it when the target names archive
/// members.
async fn download_url_file(
    http: &reqwest::Client,
    dependency: &Dependency,
    source: &UrlSource,
    folder: &Path,
    version: &str,
    spec: &FileSpec,
    progress: &progress::Dependency,
) -> Result<Vec<PathBuf>> {
    let url = source.download_url(&spec.input, version);
    let checksum = source
        .checksum()
        .filter(|_| source.is_url_download(&spec.input, version));
    let response =
        url_source::fetch(http, &url)
            .await
            .map_err(|cause| VendorError::FileDownloadFailed {
                file: spec.input.clone(),
                repository: dependency.repository.clone(),
                version: version.to_owned(),
                source: Box::new(cause),
            })?;

    let Some(pairs) = spec.output.extraction_pairs() else {
        let FileTarget::Rename(output) = &spec.output else {
            unreachable!("extraction_pairs returns None only for Rename");
        };
        let save_path = anchor(folder, replace_version(output, version).as_str());
        save(response, &save_path, progress).await?;
        if let Some(checksum) = &checksum
            && let Err(error) = url_source::verify(&save_path, checksum, &spec.input).await
        {
            let _ = tokio::fs::remove_file(&save_path).await;
            return Err(error);
        }
        return Ok(vec![save_path]);
    };

    let wanted: Vec<String> = pairs
        .iter()
        .map(|(from, _)| replace_version(from, version))
        .collect();
    let temp = tempfile::Builder::new()
        .prefix("vendorfiles-")
        .tempdir()
        .map_err(VendorError::from)?;
    // After redirects, so `/latest` saves under the versioned name it points at.
    let name = archive_name(response.url().as_str());
    progress.status(format!("downloading {name}"));
    save_and_extract(
        response,
        &name,
        &wanted,
        temp.path(),
        checksum.as_ref(),
        progress,
    )
    .await?;
    place_members(&temp.path().join("extracted"), &pairs, version, folder).await
}

/// The file name to save a downloaded archive under: the URL's last path segment.
///
/// The name matters, because a lone `.gz` or `.xz` extracts to its name minus the suffix.
/// Characters no file system takes become `_`, and an empty segment becomes `download`.
pub(crate) fn archive_name(url: &str) -> String {
    let segment = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.path_segments()?.next_back().map(str::to_owned))
        .unwrap_or_default();
    if segment.is_empty() {
        return "download".to_owned();
    }
    let unsafe_in_names =
        |c: char| matches!(c, '<' | '>' | ':' | '"' | '|' | '*' | '\\') || c.is_control();
    let mut name: String = segment
        .chars()
        .map(|c| if unsafe_in_names(c) { '_' } else { c })
        .collect();
    if fsx::is_reserved_on_windows(&name) {
        name.insert(name.find('.').unwrap_or(name.len()), '_');
    }
    name
}

/// Starts a streaming download of one of a dependency's release assets, with the digest GitHub
/// publishes for it.
async fn fetch_asset(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    asset: &str,
    version: &str,
) -> Result<(reqwest::Response, Option<url_source::Checksum>)> {
    let regex = dependency.release_regex.as_deref();
    let digest = github
        .release_asset_digest(repo, asset, version, regex)
        .await?;
    let response = github
        .download_release_asset(repo, asset, version, regex)
        .await?;
    Ok((response, digest))
}

/// Pulls the wanted members straight out of the asset over HTTP range requests.
///
/// Answers whether it worked, and is never an error: all of this is an optimisation over
/// downloading the asset, so every reason it cannot happen - a container that is not a ZIP,
/// storage that will not serve ranges, an index that does not hold one of the members - simply
/// hands the work back to [`download_and_extract`]. A user should never see a failure that only
/// this route could produce.
#[expect(
    clippy::too_many_arguments,
    reason = "each is a distinct input the route needs"
)]
async fn read_remotely(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    asset: &str,
    version: &str,
    wanted: &[String],
    extracted: &Path,
    progress: &progress::Dependency,
) -> bool {
    // ZIP is the only container here whose index is at the end, which is the whole basis for
    // reading one out of order. Checked by name so a tarball never costs even the one request it
    // would take to find that out.
    if !asset.to_ascii_lowercase().ends_with(".zip") {
        return false;
    }
    // Under `WORTH_RANGING` the round trips cost more than the bytes they save, and the release
    // JSON already knows how big the asset is - so a small one is ruled out without a request.
    let Ok(Some(source)) = github
        .asset_range_source(
            repo,
            asset,
            version,
            dependency.release_regex.as_deref(),
            remote_zip::WORTH_RANGING,
        )
        .await
    else {
        return false;
    };

    progress.status(format!("reading {} member(s) from {asset}", wanted.len()));
    // The transfer is unmeasured: how much of the asset is about to be read is only known once
    // the index has been, and by then most of the reading is done. The bytes are still counted
    // as they land, which is what the display actually shows.
    let transfer = progress.transfer(None);
    let (arrivals, mut arrived) = tokio::sync::mpsc::unbounded_channel();
    let source = github.range_source(source, Some(arrivals));

    let destination = extracted.to_path_buf();
    let wanted = wanted.to_vec();
    let reading =
        crate::blocking(move || remote_zip::extract_members(source, &destination, &wanted));
    // Ends when the blocking task drops the source, and with it the sender.
    let counting = async {
        while let Some(bytes) = arrived.recv().await {
            transfer.advance(bytes);
        }
    };
    let (outcome, ()) = tokio::join!(reading, counting);
    matches!(outcome, Ok(Ok(true)))
}

/// Downloads the whole asset into `temp` and extracts the wanted members from it.
#[expect(
    clippy::too_many_arguments,
    reason = "each is a distinct input the route needs"
)]
async fn download_and_extract(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    asset: &str,
    version: &str,
    wanted: &[String],
    temp: &Path,
    progress: &progress::Dependency,
) -> Result<()> {
    // Said again because the range route may have set its own status before handing the work
    // back: what happens next is a download, and the line has to say so.
    progress.status(format!("downloading {asset}"));
    let (response, digest) = fetch_asset(github, dependency, repo, asset, version).await?;
    save_and_extract(response, asset, wanted, temp, digest.as_ref(), progress).await
}

/// Saves an archive into `temp` under `archive_name` and extracts the wanted members into
/// `temp/extracted`.
async fn save_and_extract(
    response: reqwest::Response,
    archive_name: &str,
    wanted: &[String],
    temp: &Path,
    checksum: Option<&url_source::Checksum>,
    progress: &progress::Dependency,
) -> Result<()> {
    // Saved under the archive's own name: a lone `.gz` or `.xz` extracts to its name minus the
    // suffix, so a random temporary name would produce the wrong member. Its own folder keeps
    // that name, whatever it is, clear of `extracted`.
    let archive_folder = temp.join("archive");
    tokio::fs::create_dir_all(&archive_folder).await?;
    let archive_path = archive_folder.join(archive_name);
    // Reported as the extraction failure the reference prints for it, because that is what a
    // half-written archive amounts to - but carrying the reason, which used to be dropped here
    // so that extraction could rediscover the symptom and not the cause.
    save(response, &archive_path, progress)
        .await
        .map_err(|source| cannot_extract(archive_name, source))?;
    if let Some(checksum) = checksum {
        url_source::verify(&archive_path, checksum, archive_name).await?;
    }

    extract(
        archive_path,
        archive_name,
        wanted,
        temp.join("extracted"),
        progress,
    )
    .await
}

/// Extracts the `wanted` members of the archive at `path` into `target`.
pub(super) async fn extract(
    path: PathBuf,
    name: &str,
    wanted: &[String],
    target: PathBuf,
    progress: &progress::Dependency,
) -> Result<()> {
    progress.status(format!("extracting {name}"));
    let wanted = wanted.to_vec();
    crate::blocking(move || archive::extract_members(&path, &target, &wanted))
        .await?
        .map_err(|source| cannot_extract(name, source))
}

/// The reference's wording for an archive that would not open, over the reason it would not.
pub(super) fn cannot_extract(asset: &str, source: VendorError) -> VendorError {
    VendorError::CannotExtract {
        file: asset.to_owned(),
        source: Box::new(source),
    }
}

/// Moves an extracted member into the dependency folder.
///
/// Falls back to copy-then-delete when the temp directory is on another filesystem, which
/// `rename` cannot cross - the reference fails outright in that case.
async fn move_extracted(source: &Path, destination: &Path, keep_link: bool) -> Result<()> {
    let fail = |source_error: std::io::Error| VendorError::MoveFailed {
        from: source.display().to_string(),
        to: destination.display().to_string(),
        source: source_error,
    };

    // `symlink_metadata`: a link's target may already have moved into place before it.
    let kind = tokio::fs::symlink_metadata(source)
        .await
        .map_err(fail)?
        .file_type();
    if fsx::is_running_executable(destination) {
        // The archive member is a new copy of this very binary: hand the swap to `self-replace`
        // rather than trying to move onto an image the operating system has open.
        return fsx::replace_running_executable(source).await;
    }
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(fail)?;
    }
    // A link whose target does not move with it would dangle, so it is copied as its target.
    if kind.is_symlink() && !keep_link {
        fsx::replace_symlink(destination).await.map_err(fail)?;
        tokio::fs::copy(source, destination).await.map_err(fail)?;
        let _ = tokio::fs::remove_file(source).await;
        return Ok(());
    }
    if tokio::fs::rename(source, destination).await.is_ok() {
        return Ok(());
    }
    // A copy would follow a link and duplicate its target, so the link is made again instead.
    if kind.is_symlink() {
        relink(source, destination).await.map_err(fail)?;
    } else {
        fsx::replace_symlink(destination).await.map_err(fail)?;
        tokio::fs::copy(source, destination).await.map_err(fail)?;
    }
    let _ = tokio::fs::remove_file(source).await;
    Ok(())
}

/// Recreates the symlink at `source` as `destination`, pointing where it points.
#[cfg(unix)]
async fn relink(source: &Path, destination: &Path) -> std::io::Result<()> {
    let target = tokio::fs::read_link(source).await?;
    match tokio::fs::remove_file(destination).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    tokio::fs::symlink(target, destination).await
}

/// Windows only makes symlinks in Developer Mode, so a link is copied there.
#[cfg(not(unix))]
async fn relink(source: &Path, destination: &Path) -> std::io::Result<()> {
    tokio::fs::copy(source, destination).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use serde_json::json;

    use super::{InstallOptions, Mode};
    use crate::config::Workspace;
    use crate::error::VendorError;
    use crate::github::GitHubClient;
    use crate::lockfile::read_lockfile;
    use crate::model::{Dependency, RawDependency};
    use crate::ops::Session;
    use crate::ops::SyncOptions;
    use crate::progress::Reporter;
    use crate::test_server::{Route, route, serve, serve_counted};

    const REPOSITORY: &str = "https://github.com/a/b";

    async fn session(dir: &Path, config: &str) -> Session {
        std::fs::write(dir.join("vendor.json"), config).unwrap();
        let workspace = Workspace::load(dir.to_str()).await.unwrap();
        let github = GitHubClient::new(None).unwrap();
        Session::with_reporter(github, workspace, Reporter::new(false))
    }

    /// A session on the config already in `dir`.
    async fn session_at(dir: &Path) -> Session {
        let workspace = Workspace::load(dir.to_str()).await.unwrap();
        let github = GitHubClient::new(None).unwrap();
        Session::with_reporter(github, workspace, Reporter::new(false))
    }

    fn dependency(name: &str, version: &str, file: &str) -> Dependency {
        RawDependency {
            version: Some(version.to_owned()),
            repository: Some(REPOSITORY.to_owned()),
            files: serde_json::from_value(serde_json::json!([file])).unwrap(),
            ..RawDependency::default()
        }
        .resolve(name)
        .unwrap()
    }

    /// Commits `dependency` at `version` as an install that downloaded its files would.
    async fn commit(session: &mut Session, dependency: Dependency, version: &str) {
        let progress = Arc::new(session.progress.dependency(&dependency.name));
        let options = InstallOptions {
            force: true,
            ..InstallOptions::default()
        };
        let prepared = session
            .prepare(dependency, options, version.to_owned(), progress)
            .await;
        session.commit(prepared).await.unwrap();
    }

    /// Lays out `first` as installed at `v1` with `LICENSE`.
    fn installed(dir: &Path) {
        let folder = dir.join("vendor/first");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("LICENSE"), "text").unwrap();
        let lock = format!(
            r#"{{"first":{{"repository":"{REPOSITORY}","version":"v1","files":{{"LICENSE":"LICENSE"}}}}}}"#
        );
        std::fs::write(folder.join("vendor-lock.json"), lock).unwrap();
    }

    async fn stale_at(session: &Session, dependency: Dependency, version: &str) -> bool {
        let progress = Arc::new(session.progress.dependency(&dependency.name));
        session
            .prepare(
                dependency,
                InstallOptions::default(),
                version.to_owned(),
                progress,
            )
            .await
            .needs_update
    }

    async fn stale(session: &Session, dependency: Dependency) -> bool {
        let progress = Arc::new(session.progress.dependency(&dependency.name));
        session
            .prepare(
                dependency,
                InstallOptions::default(),
                "v1".to_owned(),
                progress,
            )
            .await
            .needs_update
    }

    fn first_config(extra: &str) -> String {
        format!(
            r#"{{"vendorDependencies":{{"first":{{
                "repository":"{REPOSITORY}","version":"v1","files":["LICENSE"]{extra}
            }}}}}}"#
        )
    }

    #[tokio::test]
    async fn an_installed_dependency_is_not_stale() {
        let dir = tempfile::tempdir().unwrap();
        installed(dir.path());
        let session = session(dir.path(), &first_config("")).await;

        assert!(!stale(&session, dependency("first", "v1", "LICENSE")).await);
    }

    #[tokio::test]
    async fn another_repository_at_the_same_tag_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        installed(dir.path());
        let config = first_config("").replace(REPOSITORY, "https://github.com/fork/b");
        let session = session(dir.path(), &config).await;
        let mut fork = dependency("first", "v1", "LICENSE");
        fork.repository = "https://github.com/fork/b".to_owned();
        assert!(stale(&session, fork).await);

        let mut slashed = dependency("first", "v1", "LICENSE");
        slashed.repository = format!("{REPOSITORY}/");
        let session = super::tests::session(dir.path(), &first_config("")).await;
        assert!(!stale(&session, slashed).await);
    }

    #[tokio::test]
    async fn files_the_lockfile_does_not_record_are_stale() {
        let dir = tempfile::tempdir().unwrap();
        installed(dir.path());
        let session = session(dir.path(), &first_config("")).await;

        assert!(stale(&session, dependency("first", "v1", "README.md")).await);
    }

    #[tokio::test]
    async fn an_install_the_config_does_not_describe_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        installed(dir.path());
        let config = first_config("").replace("LICENSE", "README.md");
        let session = session(dir.path(), &config).await;

        assert!(stale(&session, dependency("first", "v1", "LICENSE")).await);
    }

    #[tokio::test]
    async fn an_interrupted_install_is_stale_and_cleared_by_the_next() {
        let dir = tempfile::tempdir().unwrap();
        installed(dir.path());
        let session = session(dir.path(), &first_config("")).await;
        let forced = || InstallOptions {
            force: true,
            ..InstallOptions::default()
        };
        let progress = Arc::new(session.progress.dependency("first"));
        let mut interrupted = session
            .prepare(
                dependency("first", "v2", "README.md"),
                forced(),
                "v2".to_owned(),
                progress,
            )
            .await;
        // The old file goes and new ones land, one under the old name, then the run stops.
        super::clear_previous(&mut interrupted).await.unwrap();
        std::fs::write(dir.path().join("vendor/first/LICENSE"), "half").unwrap();
        std::fs::write(dir.path().join("vendor/first/README.md"), "half").unwrap();
        assert!(stale(&session, dependency("first", "v1", "LICENSE")).await);

        let progress = Arc::new(session.progress.dependency("first"));
        let mut next = session
            .prepare(
                dependency("first", "v1", "LICENSE"),
                forced(),
                "v1".to_owned(),
                progress,
            )
            .await;
        super::clear_previous(&mut next).await.unwrap();

        assert!(!dir.path().join("vendor/first/README.md").exists());
    }

    #[tokio::test]
    async fn a_reinstall_keeps_its_place_in_the_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        installed(dir.path());
        let lockfile = dir.path().join("vendor/first/vendor-lock.json");
        let lock = std::fs::read_to_string(&lockfile).unwrap();
        let second =
            format!(r#","second":{{"repository":"{REPOSITORY}","version":"v1","files":{{}}}}}}"#);
        std::fs::write(
            &lockfile,
            lock.trim_end().strip_suffix('}').unwrap().to_owned() + &second,
        )
        .unwrap();
        let mut session = session(dir.path(), &first_config("")).await;
        let progress = Arc::new(session.progress.dependency("first"));
        let options = InstallOptions {
            force: true,
            ..InstallOptions::default()
        };
        let mut prepared = session
            .prepare(
                dependency("first", "v1", "LICENSE"),
                options,
                "v2".to_owned(),
                progress,
            )
            .await;

        super::clear_previous(&mut prepared).await.unwrap();
        session.commit(prepared).await.unwrap();

        let names: Vec<_> = read_lockfile(&lockfile)
            .await
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(names, ["first", "second"]);
    }

    #[tokio::test]
    async fn uninstalling_an_entry_never_installed_leaves_another_entrys_file() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("LICENSE"), "first's").unwrap();
        let lock = json!({ "first": {
            "repository": REPOSITORY, "version": "v1", "files": { "LICENSE": "LICENSE" },
        }});
        std::fs::write(shared.join("vendor-lock.json"), lock.to_string()).unwrap();
        let entry = json!({
            "repository": REPOSITORY, "version": "v1", "files": ["LICENSE"],
            "vendorFolder": "./shared",
        });
        let config = json!({ "vendorDependencies": { "first": entry, "second": entry } });
        let mut session = session(dir.path(), &config.to_string()).await;

        session.uninstall("second", false).await.unwrap();

        assert!(shared.join("LICENSE").exists());
    }

    #[tokio::test]
    async fn pruning_a_shared_lockfile_keeps_other_configs_entries() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        let entry = json!({
            "repository": REPOSITORY, "version": "v1", "files": ["LICENSE"],
            "vendorFolder": "../shared",
        });
        let config = json!({ "vendorDependencies": { "first": entry } });
        let session = session(&project, &config.to_string()).await;
        let ours = session.workspace.file.display_path();
        let lock = json!({
            "other": { "repository": REPOSITORY, "version": "v1", "files": {} },
            "gone": { "repository": REPOSITORY, "version": "v1", "files": {}, "config": ours },
        });
        std::fs::write(shared.join("vendor-lock.json"), lock.to_string()).unwrap();

        session.prune_lockfiles().await.unwrap();

        let names: Vec<_> = read_lockfile(&shared.join("vendor-lock.json"))
            .await
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(names, ["other"]);
    }

    #[tokio::test]
    async fn a_delete_that_fails_leaves_the_other_dependencies_installed() {
        let base = serve(vec![
            route("/1/f.txt", 200, "", b"one"),
            route("/2/f.txt", 200, "", b"two"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let entry = |version: &str| {
            json!({
                "url": format!("{base}/{{version}}/f.txt"), "version": version,
                "files": [{ "{url}": "f.txt" }],
            })
        };
        let config = |version: &str| {
            json!({ "vendorDependencies": { "a": entry(version), "b": entry(version) } })
                .to_string()
        };
        let mut first = session(dir.path(), &config("1")).await;
        sync(&mut first, false, false).await.unwrap();
        // A folder where b's file was cannot be deleted as a file.
        let held = dir.path().join("vendor/b/f.txt");
        std::fs::remove_file(&held).unwrap();
        std::fs::create_dir_all(held.join("x")).unwrap();

        let mut second = session(dir.path(), &config("2")).await;
        let error = sync(&mut second, false, false).await.unwrap_err();

        assert!(matches!(error, VendorError::DeleteFailed { .. }), "{error}");
        assert_eq!(
            std::fs::read(dir.path().join("vendor/a/f.txt")).unwrap(),
            b"two"
        );
    }

    #[tokio::test]
    async fn a_lock_entry_the_config_does_not_list_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        installed(dir.path());
        let session = session(dir.path(), r#"{"vendorDependencies":{}}"#).await;

        assert!(stale(&session, dependency("first", "v1", "LICENSE")).await);
    }

    #[tokio::test]
    async fn a_name_field_does_not_change_where_files_are_looked_for() {
        let dir = tempfile::tempdir().unwrap();
        installed(dir.path());
        let config = first_config(r#","name":"other""#);
        let session = session(dir.path(), &config).await;
        let dependency = session.workspace.dependencies["first"]
            .resolve("first")
            .unwrap();

        assert!(!stale(&session, dependency).await);
    }

    #[tokio::test]
    async fn a_new_entry_is_saved_when_it_starts_at_the_installed_version() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path(), r#"{"vendorDependencies":{}}"#).await;

        commit(&mut session, dependency("second", "v1", "LICENSE"), "v1").await;

        let saved = Workspace::load(dir.path().to_str()).await.unwrap();
        assert_eq!(saved.dependencies["second"].version.as_deref(), Some("v1"));
    }

    #[tokio::test]
    async fn a_new_entry_keeps_its_bin() {
        // Without it, the next sync reads no `bin` and takes the links away again.
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path(), r#"{"vendorDependencies":{}}"#).await;
        let mut dependency = dependency("tree", "v1", "LICENSE");
        dependency.bin = vec!["libexec/tree/bin/tree".to_owned()];

        commit(&mut session, dependency, "v1").await;

        let saved = Workspace::load(dir.path().to_str()).await.unwrap();
        assert_eq!(
            saved.dependencies["tree"].bin.as_deref(),
            Some(&["libexec/tree/bin/tree".to_owned()][..])
        );
    }

    #[tokio::test]
    async fn changed_files_are_saved_and_the_rest_of_the_entry_kept() {
        let dir = tempfile::tempdir().unwrap();
        let config = first_config(r#", /* note */ "custom": 1"#);
        let mut session = session(dir.path(), &config).await;

        commit(&mut session, dependency("first", "v1", "README.md"), "v2").await;

        let text = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
        let expected = config
            .replace("LICENSE", "README.md")
            .replace("\"v1\"", "\"v2\"");
        assert_eq!(text, expected);
    }

    #[tokio::test]
    async fn an_entry_without_a_repository_gets_the_installed_one() {
        let dir = tempfile::tempdir().unwrap();
        let config = r#"{"vendorDependencies":{"first":{"version":"v1","files":["LICENSE"]}}}"#;
        let mut session = session(dir.path(), config).await;

        commit(&mut session, dependency("first", "v1", "LICENSE"), "v1").await;

        let saved = Workspace::load(dir.path().to_str()).await.unwrap();
        let first = &saved.dependencies["first"];
        assert_eq!(first.repository.as_deref(), Some(REPOSITORY));
    }

    #[tokio::test]
    async fn a_second_install_in_one_run_is_saved_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path(), &first_config("")).await;

        commit(&mut session, dependency("first", "v1", "LICENSE"), "v2").await;
        commit(&mut session, dependency("first", "v1", "LICENSE"), "v1").await;

        let saved = Workspace::load(dir.path().to_str()).await.unwrap();
        assert_eq!(saved.dependencies["first"].version.as_deref(), Some("v1"));
    }

    #[tokio::test]
    async fn the_config_is_saved_before_the_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path(), &first_config("")).await;
        // A folder in the lockfile's place makes writing it fail.
        std::fs::create_dir_all(dir.path().join("vendor/first/vendor-lock.json")).unwrap();

        let dependency = dependency("first", "v1", "LICENSE");
        let progress = Arc::new(session.progress.dependency("first"));
        let options = InstallOptions {
            force: true,
            ..InstallOptions::default()
        };
        let prepared = session
            .prepare(dependency, options, "v2".to_owned(), progress)
            .await;

        assert!(session.commit(prepared).await.is_err());
        let saved = Workspace::load(dir.path().to_str()).await.unwrap();
        assert_eq!(saved.dependencies["first"].version.as_deref(), Some("v2"));
    }

    #[tokio::test]
    async fn a_version_bump_rewrites_only_the_version() {
        for files in [
            r#"["LICENSE"]"#,
            r#""LICENSE""#,
            r#"{"LICENSE":"COPYING"}"#,
            r#"[{"LICENSE":"COPYING"}]"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let config = format!(
                r#"{{"vendorDependencies":{{"first":{{ /* keep */
                "repository":"{REPOSITORY}","version":"v1","files":{files}
            }}}}}}"#
            );
            let mut session = session(dir.path(), &config).await;

            let dependency = session.workspace.dependencies["first"]
                .resolve("first")
                .unwrap();
            commit(&mut session, dependency, "v2").await;

            let text = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
            assert_eq!(text, config.replace(r#""v1""#, r#""v2""#));
            let locked = read_lockfile(&dir.path().join("vendor/first/vendor-lock.json"))
                .await
                .unwrap();
            assert_eq!(locked["first"].version, "v2");
        }
    }

    async fn sync(
        session: &mut Session,
        should_update: bool,
        show_outdated_only: bool,
    ) -> crate::error::Result<()> {
        session
            .sync(SyncOptions {
                should_update,
                mode: if show_outdated_only {
                    Mode::Outdated
                } else {
                    Mode::Install
                },
                ..SyncOptions::default()
            })
            .await
    }

    fn tool_config(dependency: &serde_json::Value) -> String {
        json!({ "vendorDependencies": { "tool": dependency } }).to_string()
    }

    fn zip_bytes(members: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, bytes) in members {
            writer
                .start_file::<_, ()>(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn gz_bytes(content: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(content).unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn an_archive_is_named_after_where_its_url_lands() {
        // A lone `.gz` extracts to its own name minus the suffix, so the name has to come from
        // the redirect target, not from `/latest`.
        let base = serve(vec![
            route("/latest", 302, "Location: /files/tool.gz\r\n", b""),
            Route {
                path: "/files/tool.gz",
                status: 200,
                headers: "",
                body: gz_bytes(b"tool bytes"),
            },
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(
            dir.path(),
            &tool_config(&json!({
                "url": base, "version": "1", "files": [{ "{url}/latest": { "tool": "tool" } }],
            })),
        )
        .await;
        sync(&mut session, false, false).await.unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("vendor/tool/tool")).unwrap(),
            b"tool bytes"
        );
    }

    #[tokio::test]
    async fn an_archive_may_be_named_like_the_extraction_folder() {
        let base = serve(vec![Route {
            path: "/extracted",
            status: 200,
            headers: "",
            body: zip_bytes(&[("tool", b"tool bytes")]),
        }]);
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(
            dir.path(),
            &tool_config(&json!({
                "url": base, "version": "1", "files": [{ "{url}/extracted": ["tool"] }],
            })),
        )
        .await;
        sync(&mut session, false, false).await.unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("vendor/tool/tool")).unwrap(),
            b"tool bytes"
        );
    }

    #[test]
    fn an_archive_is_named_after_the_last_segment_of_its_url() {
        assert_eq!(
            super::archive_name("https://x.io/a/tool.tar.gz?x=1#f"),
            "tool.tar.gz"
        );
        assert_eq!(super::archive_name("https://x.io/dl/v1:2.zip"), "v1_2.zip");
        assert_eq!(super::archive_name("https://x.io/"), "download");
        // Windows device names save nowhere, so they get an underscore.
        assert_eq!(super::archive_name("https://x.io/aux.zip"), "aux_.zip");
        assert_eq!(super::archive_name("https://x.io/NUL"), "NUL_");
        assert_eq!(
            super::archive_name("https://x.io/com1.tar.gz"),
            "com1_.tar.gz"
        );
        assert_eq!(
            super::archive_name("https://x.io/console.zip"),
            "console.zip"
        );
        assert_eq!(super::archive_name("https://x.io/CONIN$"), "CONIN$_");
        assert_eq!(super::archive_name("https://x.io"), "download");
    }

    #[tokio::test]
    async fn a_url_dependency_installs_and_records_its_version() {
        let base = serve(vec![
            route("/latest", 200, "", b"v1.2.3\n"),
            route("/dl/v1.2.3", 302, "Location: /cdn/tool\r\n", b""),
            route("/cdn/tool", 200, "", b"tool bytes"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(
            dir.path(),
            &tool_config(&json!({
                "url": format!("{base}/dl/{{tag}}"),
                "latest": format!("{base}/latest"),
                "files": [{ "{url}": "tool.bin" }],
            })),
        )
        .await;
        sync(&mut session, true, false).await.unwrap();

        assert_eq!(
            std::fs::read(dir.path().join("vendor/tool/tool.bin")).unwrap(),
            b"tool bytes"
        );
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("vendor.json")).unwrap())
                .unwrap();
        let entry = &written["vendorDependencies"]["tool"];
        assert_eq!(entry["version"], "v1.2.3", "{written}");
        assert!(entry.get("repository").is_none(), "{written}");

        let lock = read_lockfile(&dir.path().join("vendor/tool/vendor-lock.json"))
            .await
            .unwrap();
        let entry = &lock["tool"];
        assert_eq!(
            entry.url.as_deref(),
            Some(format!("{base}/dl/{{tag}}").as_str())
        );
        assert_eq!(entry.repository, None);
    }

    #[tokio::test]
    async fn an_archive_url_extracts_the_named_members() {
        let archive = zip_bytes(&[("bin/tool", b"tool bytes"), ("README", b"readme")]);
        let base = serve(vec![Route {
            path: "/a.zip?x=1",
            status: 200,
            headers: "",
            body: archive,
        }]);
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(
            dir.path(),
            &tool_config(&json!({
                "url": base, "version": "1",
                "files": [{ "{url}/a.zip?x=1": { "bin/tool": "tool" } }],
            })),
        )
        .await;
        sync(&mut session, false, false).await.unwrap();

        let folder = dir.path().join("vendor/tool");
        assert_eq!(std::fs::read(folder.join("tool")).unwrap(), b"tool bytes");
        assert!(!folder.join("README").exists());
    }

    #[tokio::test]
    async fn a_refused_link_leaves_the_install_and_the_other_file_alone() {
        let exe = if cfg!(windows) { ".exe" } else { "" };
        let command = format!("tree/bin/tool{exe}");
        let archive = zip_bytes(&[(command.as_str(), b"tool bytes")]);
        let base = serve(vec![Route {
            path: "/a.zip",
            status: 200,
            headers: "",
            body: archive,
        }]);
        let dir = tempfile::tempdir().unwrap();
        let files = json!([{ "{url}/a.zip": { "tree/": "libexec/tool/" } }]);
        let plain = tool_config(&json!({ "url": base, "version": "1", "files": files }));
        let mut session = session(dir.path(), &plain).await;
        sync(&mut session, false, false).await.unwrap();
        let folder = dir.path().join("vendor/tool");
        let installed = folder.join(command.replacen("tree/", "libexec/tool/", 1));
        assert!(installed.is_file());

        // Someone else's file holds the name the link needs.
        let link = if cfg!(windows) { "tool.exe" } else { "tool" };
        std::fs::write(folder.join(link), "mine").unwrap();
        let linked = tool_config(&json!({
            "url": base, "version": "1", "files": files,
            "bin": [format!("libexec/tool/bin/tool{exe}")],
        }));
        let mut session = super::tests::session(dir.path(), &linked).await;
        let error = sync(&mut session, false, false)
            .await
            .expect_err("in the way");
        assert!(error.to_string().contains("in the way"), "{error}");
        assert!(installed.is_file(), "the working install is untouched");
        let lock = read_lockfile(&folder.join("vendor-lock.json"))
            .await
            .unwrap();
        assert_eq!(
            lock["tool"].bin,
            Vec::<String>::new(),
            "the refused link is not recorded"
        );

        // Doing what the error says leaves the other file where it was.
        let mut session = super::tests::session(dir.path(), &plain).await;
        sync(&mut session, false, false).await.unwrap();
        assert_eq!(std::fs::read_to_string(folder.join(link)).unwrap(), "mine");

        // So does uninstalling while the config still names the link.
        let mut session = super::tests::session(dir.path(), &linked).await;
        session.uninstall("tool", false).await.unwrap();
        assert_eq!(std::fs::read_to_string(folder.join(link)).unwrap(), "mine");
    }

    #[tokio::test]
    async fn a_link_on_a_pattern_output_fails_before_anything_is_written() {
        let exe = if cfg!(windows) { ".exe" } else { "" };
        let archive = zip_bytes(&[
            (format!("dist/tool{exe}").as_str(), b"dist"),
            (format!("x/tool{exe}").as_str(), b"tool"),
        ]);
        let base = serve(vec![Route {
            path: "/a.zip",
            status: 200,
            headers: "",
            body: archive,
        }]);
        let dir = tempfile::tempdir().unwrap();
        let config = tool_config(&json!({
            "url": base, "version": "1",
            "files": [{ "{url}/a.zip": {
                "dist/*": "./",
                format!("x/tool{exe}"): format!("libexec/x/tool{exe}"),
            } }],
            "bin": [format!("libexec/x/tool{exe}")],
        }));
        let mut session = session(dir.path(), &config).await;

        let error = sync(&mut session, false, false).await.unwrap_err();
        assert!(
            error.to_string().contains("would replace the file"),
            "{error}"
        );
        assert!(!dir.path().join("vendor/tool").exists());
    }

    #[tokio::test]
    async fn bin_links_a_command_out_of_its_tree_and_uninstall_removes_both() {
        let exe = if cfg!(windows) { ".exe" } else { "" };
        let command = format!("tree/bin/tool{exe}");
        let archive = zip_bytes(&[
            (command.as_str(), b"tool bytes"),
            ("tree/lib/data", b"data"),
        ]);
        let base = serve(vec![Route {
            path: "/a.zip",
            status: 200,
            headers: "",
            body: archive,
        }]);
        let dir = tempfile::tempdir().unwrap();
        let config = tool_config(&json!({
            "url": base, "version": "1",
            "files": [{ "{url}/a.zip": { "tree/": "libexec/tool/" } }],
            "bin": [format!("libexec/tool/bin/tool{exe}")],
        }));
        let mut session = session(dir.path(), &config).await;
        sync(&mut session, false, false).await.unwrap();

        let folder = dir.path().join("vendor/tool");
        assert_eq!(
            std::fs::read(folder.join(format!("libexec/tool/bin/tool{exe}"))).unwrap(),
            b"tool bytes"
        );
        let links: Vec<String> = if cfg!(windows) {
            vec!["tool.shim".to_owned(), "tool.exe".to_owned()]
        } else {
            vec!["tool".to_owned()]
        };
        for link in &links {
            assert!(
                std::fs::symlink_metadata(folder.join(link)).is_ok(),
                "{link} was written"
            );
        }
        let lock = read_lockfile(&folder.join("vendor-lock.json"))
            .await
            .unwrap();
        assert_eq!(lock["tool"].bin, links);

        // A link removed by hand makes the dependency stale, and the next sync puts it back.
        let dependency = RawDependency {
            url: Some(base.clone()),
            version: Some("1".to_owned()),
            files: serde_json::from_value(json!([{ "{url}/a.zip": { "tree/": "libexec/tool/" } }]))
                .unwrap(),
            bin: Some(vec![format!("libexec/tool/bin/tool{exe}")]),
            ..RawDependency::default()
        }
        .resolve("tool")
        .unwrap();
        assert!(!stale_at(&session, dependency.clone(), "1").await);
        std::fs::remove_file(folder.join(&links[0])).unwrap();
        assert!(stale_at(&session, dependency, "1").await);
        sync(&mut session, false, false).await.unwrap();
        assert!(std::fs::symlink_metadata(folder.join(&links[0])).is_ok());

        let mut session = super::tests::session(dir.path(), &config).await;
        session.uninstall("tool", false).await.unwrap();
        for link in &links {
            assert!(
                std::fs::symlink_metadata(folder.join(link)).is_err(),
                "{link}"
            );
        }
        assert!(
            !folder.join("libexec").exists(),
            "the emptied tree folder goes too"
        );
    }

    #[tokio::test]
    async fn a_missing_file_fails_naming_it_and_writes_nothing() {
        let base = serve(vec![]);
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(
            dir.path(),
            &tool_config(&json!({
                "url": base, "version": "1", "files": [{ "{url}/gone.js": "gone.js" }],
            })),
        )
        .await;
        let error = sync(&mut session, false, false).await.unwrap_err();

        let VendorError::FileDownloadFailed { file, source, .. } = &error else {
            panic!("{error}")
        };
        assert_eq!(file, "{url}/gone.js");
        assert!(
            matches!(**source, VendorError::RequestFailed { status: 404, .. }),
            "{source}"
        );
        assert!(!dir.path().join("vendor/tool/gone.js").exists());
        let lock = read_lockfile(&dir.path().join("vendor/tool/vendor-lock.json")).await;
        assert!(lock.map_or(true, |l| l.get("tool").is_none_or(|entry| entry.pending)));
    }

    #[tokio::test]
    async fn a_changed_url_downloads_again() {
        let (base, hits) = serve_counted(vec![
            route("/v1/f.txt", 200, "", b"one"),
            route("/v2/f.txt", 200, "", b"two"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let config = |path: &str| {
            tool_config(&json!({
                "url": format!("{base}/{path}"), "files": [{ "{url}": "f.txt" }],
            }))
        };
        let mut first = session(dir.path(), &config("v1/f.txt")).await;
        sync(&mut first, false, false).await.unwrap();
        let mut second = session(dir.path(), &config("v2/f.txt")).await;
        sync(&mut second, false, false).await.unwrap();

        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            std::fs::read(dir.path().join("vendor/tool/f.txt")).unwrap(),
            b"two"
        );
    }

    #[tokio::test]
    async fn a_config_only_bump_downloads_nothing_and_leaves_the_lockfile() {
        let (base, hits) = serve_counted(vec![
            route("/1/f.txt", 200, "", b"one"),
            route("/2/f.txt", 200, "", b"two"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(
            dir.path(),
            &tool_config(&json!({
                "version": "1",
                "url": format!("{base}/{{version}}/f.txt"),
                "files": [{ "{url}": "f.txt" }],
            })),
        )
        .await;
        sync(&mut session, false, false).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let tool = session.workspace.dependencies["tool"]
            .resolve("tool")
            .unwrap();
        let bumped = session
            .install(
                tool,
                InstallOptions {
                    should_update: true,
                    new_version: Some("2".to_owned()),
                    mode: Mode::ConfigOnly,
                    ..InstallOptions::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(bumped.as_deref(), Some("2"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let written = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
        assert!(written.contains(r#""version":"2""#), "{written}");
        let lock = read_lockfile(&dir.path().join("vendor/tool/vendor-lock.json"))
            .await
            .unwrap();
        assert_eq!(lock["tool"].version, "1");

        // The next plain sync sees the config ahead of the lockfile and installs.
        let mut machine = session_at(dir.path()).await;
        sync(&mut machine, false, false).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            std::fs::read(dir.path().join("vendor/tool/f.txt")).unwrap(),
            b"two"
        );
    }

    #[tokio::test]
    async fn an_unversioned_url_dependency_installs_once() {
        let (base, hits) = serve_counted(vec![route("/f.txt", 200, "", b"data")]);
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(
            dir.path(),
            &tool_config(&json!({
                "url": format!("{base}/f.txt"), "files": [{ "{url}": "f.txt" }],
            })),
        )
        .await;
        sync(&mut session, true, false).await.unwrap();
        sync(&mut session, true, false).await.unwrap();
        sync(&mut session, true, true).await.unwrap();

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let written = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
        assert!(!written.contains("\"version\""), "{written}");
    }

    /// The sha256 of `bytes`, in lowercase hex.
    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        sha2::Sha256::digest(bytes)
            .iter()
            .fold(String::new(), |mut hex, byte| {
                use std::fmt::Write as _;
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    }

    /// A tool whose latest page names its file and publishes its digest, as GIMP's does.
    fn found_tool(base: &str) -> serde_json::Value {
        json!({
            "url": format!("{base}/dl/{{file}}"),
            "latest": {
                "url": format!("{base}/latest.json"),
                "json": "version",
                "find": { "file": { "json": "file" }, "sha256": { "json": "sha256" } },
            },
            "files": [{ "{url}": "tool.bin" }],
        })
    }

    #[tokio::test]
    async fn found_values_pick_the_download_and_stay_in_the_lock() {
        let page = format!(
            r#"{{"version":"1.2.3","file":"tool-1.2.3-2.bin","sha256":"{}"}}"#,
            sha256_hex(b"tool bytes")
        );
        let (base, requests) = serve_counted(vec![
            route("/latest.json", 200, "", page.as_bytes()),
            route("/dl/tool-1.2.3-2.bin", 200, "", b"tool bytes"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut first = session(dir.path(), &tool_config(&found_tool(&base))).await;
        sync(&mut first, true, false).await.unwrap();

        assert_eq!(
            std::fs::read(dir.path().join("vendor/tool/tool.bin")).unwrap(),
            b"tool bytes"
        );
        let lock = read_lockfile(&dir.path().join("vendor/tool/vendor-lock.json"))
            .await
            .unwrap();
        assert_eq!(lock["tool"].version, "1.2.3");
        assert_eq!(lock["tool"].values["file"], "tool-1.2.3-2.bin");
        // One lookup for the version and its values, then the download.
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);

        // A plain sync at the recorded version takes the values from the lock, asking nothing.
        std::fs::remove_file(dir.path().join("vendor/tool/tool.bin")).unwrap();
        let config = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
        let mut again = session(dir.path(), &config).await;
        sync(&mut again, false, false).await.unwrap();
        assert!(dir.path().join("vendor/tool/tool.bin").exists());
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_download_that_misses_its_published_digest_is_removed() {
        let page = format!(
            r#"{{"version":"1.2.3","file":"tool.bin","sha256":"{}"}}"#,
            sha256_hex(b"other bytes")
        );
        let base = serve(vec![
            route("/latest.json", 200, "", page.as_bytes()),
            route("/dl/tool.bin", 200, "", b"tool bytes"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path(), &tool_config(&found_tool(&base))).await;
        let error = sync(&mut session, true, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("does not match its published sha256"),
            "{error}"
        );
        assert!(!dir.path().join("vendor/tool/tool.bin").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_member_that_resolves_outside_the_extraction_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "host file").unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("tool"), "host tool").unwrap();

        let extracted = dir.path().join("extracted");
        std::fs::create_dir(&extracted).unwrap();
        std::os::unix::fs::symlink(&secret, extracted.join("LICENSE")).unwrap();
        // A folder on the way that is a link leads out as well.
        std::os::unix::fs::symlink(&outside, extracted.join("bin")).unwrap();

        let folder = dir.path().join("vendor");
        for member in ["LICENSE", "bin/tool"] {
            let pairs = [(member.to_owned(), member.to_owned())];
            let error = super::place_members(&extracted, &pairs, "1", &folder)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("outside the extracted archive"),
                "{error}"
            );
            assert!(!folder.join(member).exists(), "{member}");
        }
        assert!(outside.join("tool").exists());
    }
}
