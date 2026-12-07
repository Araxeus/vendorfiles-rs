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

use crate::bin_links;
use crate::error::{Result, VendorError};
use crate::fsx::anchor;
use crate::lockfile::{
    LockFiles, VendorLock, config_files_to_lock_files, flat_files, previous_from, read_entry,
    retire_folder_entry, save_path, saved_folder, write_lockfile,
};
use crate::model::{Dependency, Placement, RawDependency, Source, files_config_value};
use crate::ops::expand::Planned;
use crate::ops::installer_run::run_installer;
use crate::ops::report::{ReleaseLink, outdated_line};
use crate::ops::{Change, OpResult, Output, Session};
use crate::progress;
use crate::trust::{Need, TrustRequest};

/// How an install should behave.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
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
#[non_exhaustive]
pub struct Prepared {
    pub dependency: Dependency,
    pub options: InstallOptions,
    pub folder: PathBuf,
    pub lockfile_path: PathBuf,
    pub(super) config_path: PathBuf,
    /// The `savePath` the lock entry records, with `singleLockfile` only.
    save_path: Option<String>,
    /// The config that owns the lock entry, recorded when the lockfile lies outside its folder.
    owner: Option<String>,
    /// Whether the config may run installers and write outside its own folder: it is the user's
    /// own, or `--trust` vouches for it.
    pub(super) trusted: bool,
    pub version: String,
    pub needs_update: bool,
    /// The dependency's lock entry as it stood before this run, read before any download so a
    /// concurrent commit to a shared lockfile cannot hide it from the cleanup.
    pub previous: Option<VendorLock>,
    /// This dependency's line in the display. Shared because the download stage runs on its
    /// own task while `commit` waits to settle the same line.
    pub progress: Arc<progress::Dependency>,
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
        // A config that needs trust fails the command as a whole, so no row is blamed for it.
        match self.check().await {
            Err(error) if !matches!(error, VendorError::Untrusted(_)) => {
                Err(blame(&self.progress, error))
            }
            checked => checked,
        }
    }

    async fn check(&mut self) -> Result<()> {
        let dependency = &self.dependency;
        if let Some(error) = self.blocked.take() {
            return Err(error);
        }
        if let Some(need) = self.untrusted() {
            return Err(VendorError::Untrusted(Box::new(TrustRequest {
                config: self.config_path.clone(),
                needs: vec![need],
            })));
        }
        if let Placement::Installer(_) = dependency.placement {
            return Ok(());
        }
        // Validation sees only literal outputs. A folder or pattern's are known once expanded.
        if let Some(plan) = &self.plan {
            let bin = dependency.placement.bin();
            bin_links::check(&dependency.name, bin, &flat_files(&plan.files))?;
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
    pub(super) fn project(&self) -> &Path {
        self.config_path.parent().unwrap_or_else(|| Path::new("."))
    }

    /// What this install needs trust for, or `None` when the config is trusted or the user
    /// trusted exactly this before.
    fn untrusted(&self) -> Option<Need> {
        if self.trusted {
            return None;
        }
        let files = lock_files(self.plan.as_ref(), &self.dependency, &self.version);
        let files = flat_files(&files);
        let writes = [self.folder.clone(), self.lockfile_path.clone()]
            .into_iter()
            .chain(files.iter().map(|file| anchor(&self.folder, file)));
        Need::of(&self.dependency, self.project(), writes)
            .filter(|need| !need.is_recorded(&self.config_path))
    }

    /// The lock entry of an install that has started writing `files` and not finished.
    pub(super) fn pending_entry(&self, files: LockFiles) -> VendorLock {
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
    /// v3.0.0 could write the default vendor folder into a newly added font entry.
    /// Once the user removes that override, also lock the old per-folder record for cleanup.
    fn old_font_folder(&self, dep: &Dependency) -> Option<PathBuf> {
        if !dep.placement.is_fonts()
            || dep.vendor_folder.is_some()
            || self.workspace.config.single_lockfile.is_some()
        {
            return None;
        }
        let old = self.workspace.dependency_folder(
            Some(self.workspace.defaults.vendor_folder.as_deref()?),
            &dep.name,
        );
        let project = self.workspace.file.settings.path.parent()?;
        (old != self
            .workspace
            .dependency_folder(dep.folder_key(), &dep.name)
            && (self.trust || old.starts_with(project)))
        .then_some(old)
    }

    pub(super) fn install_folders(&self, dep: &Dependency) -> impl Iterator<Item = PathBuf> {
        std::iter::once(
            self.workspace
                .dependency_folder(dep.folder_key(), &dep.name),
        )
        .chain(self.old_font_folder(dep))
    }

    /// Collects the approvals needed to sync this config without installing anything.
    ///
    /// # Errors
    /// Returns configuration, version lookup and file selection errors.
    pub async fn trust_request(&self) -> Result<TrustRequest> {
        let mut request = TrustRequest {
            config: self.workspace.file.settings.path.clone(),
            needs: Vec::new(),
        };
        let options = crate::ops::SyncOptions {
            force: true,
            ..Default::default()
        };
        for (mut dep, options) in self.plans(&options)? {
            let version = self.decide_version(&dep, &options).await?;
            self.attach_values(&mut dep, &version).await?;
            let progress = Arc::new(progress::Dependency::detached(&dep.name));
            let mut prepared = self.prepare(dep, options, version, progress).await;
            // Explicit config selection grants this invocation implicit trust. Here we want to
            // record the same needs a subsequent invocation would see through discovery.
            prepared.trusted = false;
            self.expand(&mut prepared).await;
            if let Some(error) = prepared.blocked.take() {
                return Err(error);
            }
            request.needs.extend(prepared.untrusted());
        }
        Ok(request)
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
        } else if options.mode == Mode::Outdated
            && !version.is_empty()
            && dependency.version.as_deref() != Some(&version)
        {
            // The config still needs a bump even if the installed files already match.
            true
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
            trusted: self.trust,
            version,
            needs_update,
            previous,
            progress,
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
        let installed = if let (Placement::Installer(installer), Some(staging)) =
            (&dependency.placement, staging)
        {
            progress.committing("running installer");
            Some(
                run_installer(
                    &dependency,
                    installer.clone(),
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

        let files = lock_files(plan.as_ref(), &dependency, &version);
        if let Some(old) = self.old_font_folder(&dependency) {
            crate::fonts::retire_old_folder(&dependency, &config_path, &old, &files)
                .await
                .map_err(|error| blame(&progress, error))?;
        }
        let shortcuts = settle(&dependency, &config_path, &folder, &files)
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
                bin: dependency.link_files(),
                installed,
                save_path,
                config: owner,
                pending: false,
                values: found_values(&dependency),
                shortcut_targets: crate::shortcuts::targets(dependency.placement.shortcuts()),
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
        if needs_update {
            self.note_change(dependency, version).await;
        }
        if self.output == Output::Json {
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

    /// Records that `dependency` moves to `version`. Does nothing when the version stays the
    /// same. Only JSON output looks up the release.
    async fn note_change(&mut self, dependency: &Dependency, version: &str) {
        if version.is_empty() || dependency.version.as_deref() == Some(version) {
            return;
        }
        let release = match self.output {
            Output::Json => self.release_of(dependency, version).await,
            Output::Human | Output::Pr => None,
        };
        self.changes.push(Change {
            name: dependency.name.clone(),
            source: dependency.repository.clone(),
            link: dependency.link().into_owned(),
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
        let (published, date) = release
            .published_at
            .map(|at| (at.as_second(), at.to_string()))
            .unzip();
        Some(ReleaseLink {
            url: release.html_url.to_string(),
            published,
            date,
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
        bin: Some(dependency.placement.bin().to_vec()).filter(|bin| !bin.is_empty()),
        hash_version_file: dependency.hash_version_file.clone(),
        vendor_folder: dependency.vendor_folder.clone(),
        release_regex: dependency.release_regex.clone(),
        locked: dependency.locked.then_some(true),
        shortcut: dependency.shortcut.clone(),
        install: dependency.placement.install_value(),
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

/// Marks a dependency's row failed and hands the error straight back.
///
/// For the stages that have to report their own failures. `download` runs on its own task and
/// `commit` is handed the dependency by value, so in both cases the caller is left holding an
/// error with nothing in it to say which dependency it belonged to - `sync` awaits a
/// `Result<Prepared>` and, on the `Err` side, never learns the name. Reported here, the row is
/// settled and the plain line written while the name is still in scope.
pub(super) fn blame(progress: &progress::Dependency, error: VendorError) -> VendorError {
    progress.failed(&error.brief());
    error
}

/// The files an install records: none for an installer, else what it planned or declared.
pub(super) fn lock_files(
    plan: Option<&Planned>,
    dependency: &Dependency,
    version: &str,
) -> LockFiles {
    match (&dependency.placement, plan) {
        (Placement::Installer(_), _) => LockFiles::new(),
        (_, Some(plan)) => plan.files.clone(),
        (_, None) => config_files_to_lock_files(&dependency.files, version),
    }
}

/// Makes a dependency's files usable once they are in place: fonts are registered, and menu
/// shortcuts written. Returns the shortcuts' paths. An installer makes its own shortcuts.
fn settle(
    dependency: &Dependency,
    config_path: &Path,
    folder: &Path,
    files: &LockFiles,
) -> Result<Vec<String>> {
    match &dependency.placement {
        Placement::Files { shortcuts, .. } => {
            crate::shortcuts::write(&dependency.name, config_path, folder, shortcuts)
        }
        Placement::Fonts => {
            let fonts = anchored(folder, files);
            crate::fonts::register(&dependency.name, config_path, folder, &fonts)?;
            Ok(Vec::new())
        }
        Placement::Installer(_) => Ok(Vec::new()),
    }
}

/// The files of `files`, each anchored at `folder`.
pub(super) fn anchored(folder: &Path, files: &LockFiles) -> Vec<PathBuf> {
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

#[cfg(test)]
mod tests;
