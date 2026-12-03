//! `uninstall` - remove a dependency's files, its lock entry, and its config entry.

use crate::error::{Result, VendorError};
use crate::fsx::delete_file_and_empty_folders;
use crate::installer::{self, Installed};
use crate::lockfile::{
    LOCKFILE_NAME, Lockfile, VendorLock, delete_root, literal_outputs, read_existing, saved_folder,
    to_json, write_string,
};
use crate::model::RawDependency;
use crate::ops::Session;
use std::path::{Path, PathBuf};

impl Session {
    /// Removes a dependency entirely.
    ///
    /// A file the user already removed must not stop the config entry from going away, so a
    /// missing file counts as deleted. A file that *refuses* to be deleted is the opposite case
    /// and stops the run: the config entry and the lockfile are what record that the file is
    /// there, and dropping them while the file survives leaves something on disk that nothing
    /// knows about. Windows produces this whenever the file is an executable that is running.
    /// Nothing has been removed from the config at that point, so closing the program and
    /// running the command again finishes the job.
    ///
    /// `keep` leaves the files and any installed program alone, and only drops the config and
    /// lockfile entries.
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::DependencyNotFound`] when the config has no such entry,
    /// [`VendorError::DeleteFailed`] for a file that could not be removed, or a write error if
    /// the lockfile or config cannot be updated.
    pub async fn uninstall(&mut self, name: &str, keep: bool) -> Result<()> {
        let _held = self.lock_mutation().await?;
        let folders = self
            .workspace
            .dependencies
            .get(name)
            .map(|raw| self.workspace.dependency_folder(raw.folder_key(), name));
        let _files = self.workspace.lock_folders(folders).await?;
        let outcome = self.remove(name, keep).await;

        // Closed before the error leaves, so earlier outcome rows print above it.
        if outcome.is_err() {
            self.progress.end();
        }
        outcome
    }

    async fn remove(&mut self, name: &str, keep: bool) -> Result<()> {
        let progress = self.progress.dependency(name);
        progress.status(if keep {
            "removing from the config"
        } else {
            "removing files"
        });
        let Teardown {
            folder,
            lockfile_path,
            lockfile,
            legacy,
            owned,
            shortcuts,
            fonts,
        } = self.teardown(name).await?;
        if let Some(installed) = owned.installed.clone() {
            if !keep {
                progress.status("running uninstaller");
            }
            let removal =
                installer::uninstall(&self.workspace.file.settings.path, name, installed, keep)
                    .await
                    .inspect_err(|error| progress.failed(&error.brief()))?;
            if let installer::Removal::Forgotten(Some(note)) = removal {
                progress.note(note);
            }
        }
        if !keep {
            crate::shortcuts::remove(name, &self.workspace.file.settings.path, &shortcuts)?;
            let fallback = if fonts { owned.paths() } else { Vec::new() };
            crate::fonts::unregister(name, &self.workspace.file.settings.path, &fallback)?;
            owned
                .delete()
                .await
                .inspect_err(|error| progress.failed(&error.brief()))?;
            if fonts {
                crate::fonts::refresh(&folder);
            }
        }

        let removed_lock = lockfile.contains_key(name) || legacy.is_some();
        if let Some((path, entries)) = legacy {
            drop_lock_entry(name, entries, &path, &folder).await?;
        }
        if lockfile.contains_key(name) {
            drop_lock_entry(name, lockfile, &lockfile_path, &folder).await?;
        }

        self.workspace.dependencies.shift_remove(name);
        self.workspace.file.document.remove_dependency(name)?;
        self.workspace.file.write().await?;

        if keep {
            progress.forgotten(removed_lock);
        } else {
            progress.uninstalled();
        }
        Ok(())
    }
}

/// What uninstalling a dependency would do.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct UninstallPlan {
    pub name: String,
    /// The version the config holds, if any.
    pub version: Option<String>,
    /// Where the config puts its files.
    pub folder: PathBuf,
    /// Whether `--keep` leaves files and programs in place.
    pub keep: bool,
    /// Owned files that exist and would be deleted.
    pub deletes: Vec<PathBuf>,
    /// The program an uninstaller would remove, by the name it was installed under.
    pub program: Option<String>,
    /// Where the system records that program: its Apps & Features key, or its package name.
    pub registered: Option<String>,
    /// A program or package vendor has no record of installing here for this workspace, which
    /// stays installed.
    pub unowned_package: Option<String>,
    /// Menu shortcuts that would go.
    pub shortcuts: Vec<PathBuf>,
    /// The config file the entry leaves.
    pub config: PathBuf,
    /// The lockfile the entry leaves, when it has one.
    pub lockfile: Option<PathBuf>,
    /// Whether fonts would be unregistered.
    pub fonts: bool,
}

impl Session {
    /// Works out what [`uninstall`](Self::uninstall) would do, changing nothing.
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::DependencyNotFound`] when the config has no such entry.
    pub async fn plan_uninstall(&self, name: &str, keep: bool) -> Result<UninstallPlan> {
        let Teardown {
            folder,
            lockfile_path,
            lockfile,
            owned,
            shortcuts,
            fonts,
            legacy,
        } = self.teardown(name).await?;
        let mut plan = UninstallPlan {
            name: name.to_owned(),
            version: self.workspace.dependencies[name].version.clone(),
            folder,
            keep,
            deletes: Vec::new(),
            program: None,
            registered: None,
            unowned_package: None,
            shortcuts: Vec::new(),
            config: self.workspace.file.settings.path.clone(),
            lockfile: None,
            fonts: false,
        };
        if lockfile.contains_key(name) {
            plan.lockfile = Some(lockfile_path);
        }
        if plan.lockfile.is_none() {
            plan.lockfile = legacy.map(|(path, _)| path);
        }
        if keep {
            return Ok(plan);
        }

        if let Some(installed) = owned.installed.clone() {
            let shown = installed.shown().unwrap_or(name).to_owned();
            if installer::runs_here(installed.kind)
                && installer::owns(&self.workspace.file.settings.path, name, &installed).await
            {
                plan.program = Some(shown);
                plan.registered = installed.uninstall_key.or(installed.package);
            } else {
                plan.unowned_package = Some(shown);
            }
        }
        plan.shortcuts = shortcuts
            .iter()
            .filter_map(|name| crate::shortcuts::location(name))
            .filter(|path| path.exists())
            .collect();
        plan.fonts = fonts;
        // Only files are deleted. A folder goes once it is empty.
        for path in owned.paths() {
            let file = std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_dir());
            if file && !plan.deletes.contains(&path) {
                plan.deletes.push(path);
            }
        }
        Ok(plan)
    }
}

/// What removing a dependency takes off the machine, gathered before anything changes.
struct Teardown {
    /// Where the config puts the dependency.
    folder: PathBuf,
    lockfile_path: PathBuf,
    /// The lockfile as it stands, when it reads.
    lockfile: Lockfile,
    legacy: Option<(PathBuf, Lockfile)>,
    owned: Owned,
    /// The menu shortcuts its lock entry records.
    shortcuts: Vec<String>,
    /// Whether its files are registered as fonts.
    fonts: bool,
}

impl Session {
    /// Works out what removing `name` takes off the machine, for [`uninstall`](Self::uninstall)
    /// to carry out and [`plan_uninstall`](Self::plan_uninstall) to report.
    async fn teardown(&self, name: &str) -> Result<Teardown> {
        let dependency = self.workspace.dependencies.get(name).ok_or_else(|| {
            VendorError::DependencyNotFound {
                name: name.to_owned(),
                path: self.workspace.file.display_path(),
            }
        })?;
        let folder = self
            .workspace
            .dependency_folder(dependency.folder_key(), name);
        let lockfile_path = self.workspace.lockfile_path(&folder);
        let single = self.workspace.config.single_lockfile.is_some();
        let lockfile = read_existing(&lockfile_path).await?;
        let legacy_path = folder.join(LOCKFILE_NAME);
        let legacy = if single && legacy_path != lockfile_path {
            let entries = read_existing(&legacy_path).await?;
            entries.contains_key(name).then_some((legacy_path, entries))
        } else {
            None
        };
        let mut locked = lockfile.get(name).cloned();
        if locked.is_none()
            && let Some((_, entries)) = &legacy
        {
            locked = entries.get(name).cloned();
            if let Some(entry) = &mut locked
                && let Some(saved) = saved_folder(&folder, entry)
            {
                entry.save_path = Some(saved.display().to_string());
            }
        }
        let shortcuts = locked
            .as_ref()
            .map(|entry| entry.shortcuts.clone())
            .unwrap_or_default();
        let owned = Owned::find(
            name,
            dependency,
            &folder,
            &lockfile_path,
            &lockfile,
            locked,
            self,
        );
        Ok(Teardown {
            folder,
            lockfile_path,
            lockfile,
            legacy,
            owned,
            shortcuts,
            fonts: dependency.installs_fonts(),
        })
    }
}

/// The files a dependency owns, by the lockfile and by the config.
struct Owned {
    /// Where the lock entry says the files were installed.
    locked_folder: PathBuf,
    locked_files: Vec<String>,
    /// Where the config puts the dependency today.
    folder: PathBuf,
    declared_files: Vec<String>,
    /// What an installer put on the machine, which its uninstaller takes off again.
    installed: Option<Installed>,
}

impl Owned {
    fn find(
        name: &str,
        dependency: &RawDependency,
        folder: &Path,
        lockfile_path: &Path,
        lockfile: &Lockfile,
        locked: Option<VendorLock>,
        session: &Session,
    ) -> Self {
        // A config that is not the user's own stays inside its folder, and its lockfile inside
        // the folder each entry describes.
        let trusted = session.trust;
        let config = &session.workspace.file.settings.path;
        let project = config.parent().unwrap_or_else(|| Path::new("."));
        // With `singleLockfile` the files may sit where the entry was installed, not where the
        // config points today.
        let lock_dir = lockfile_path.parent().unwrap_or_else(|| Path::new("."));
        let literal: std::collections::HashSet<PathBuf> = literal_outputs(
            dependency.files.as_deref().unwrap_or_default(),
            dependency.version.as_deref().unwrap_or_default(),
        )
        .iter()
        .map(|file| crate::fsx::anchor(folder, file))
        .filter(|path| trusted || path.starts_with(project))
        .collect();
        let root = locked
            .as_ref()
            .and_then(|entry| delete_root(lock_dir, entry, folder, project, trusted));
        let locked_folder = root.clone().unwrap_or_else(|| folder.to_path_buf());
        let locked_files = match (&locked, &root) {
            (Some(entry), Some(root)) => entry
                .outputs()
                .into_iter()
                .filter(|file| {
                    let path = crate::fsx::anchor(root, file);
                    path.starts_with(root) || literal.contains(&path)
                })
                .collect(),
            _ => Vec::new(),
        };

        // The lock entry is the record of what was installed, so the config is consulted only
        // without one. An installer's download never lands in the folder, so a file there under
        // its name is someone else's.
        let declared = if locked.is_some() || matches!(dependency.installer(name), Ok(Some(_))) {
            Vec::new()
        } else {
            let mut declared = literal_outputs(
                dependency.files.as_deref().unwrap_or_default(),
                dependency.version.as_deref().unwrap_or_default(),
            );
            // Only a link that is exactly what `bin` writes: the name may hold someone else's
            // file, if the link was refused.
            declared.extend(
                crate::bin_links::links(dependency.bin.as_deref().unwrap_or_default())
                    .into_iter()
                    .filter(|link| {
                        crate::bin_links::is_ours(&crate::fsx::anchor(folder, &link.file), link)
                    })
                    .map(|link| link.file),
            );
            // A folder many dependencies share holds files other entries installed.
            let claimed: std::collections::HashSet<PathBuf> = lockfile
                .iter()
                .filter(|(other, _)| *other != name)
                .flat_map(|(_, entry)| {
                    let root =
                        saved_folder(lock_dir, entry).unwrap_or_else(|| lock_dir.to_path_buf());
                    entry
                        .outputs()
                        .into_iter()
                        .map(move |file| crate::fsx::anchor(&root, &file))
                })
                .collect();
            declared.retain(|file| {
                let path = crate::fsx::anchor(folder, file);
                !claimed.contains(&path) && (trusted || path.starts_with(project))
            });
            declared
        };
        Self {
            locked_folder,
            locked_files,
            folder: folder.to_path_buf(),
            declared_files: declared,
            installed: locked.and_then(|entry| entry.installed),
        }
    }

    /// Every owned file, anchored at its folder.
    fn paths(&self) -> Vec<std::path::PathBuf> {
        let locked = self
            .locked_files
            .iter()
            .map(|file| crate::fsx::anchor(&self.locked_folder, file));
        let declared = self
            .declared_files
            .iter()
            .map(|file| crate::fsx::anchor(&self.folder, file));
        locked.chain(declared).collect()
    }

    /// Deletes every owned file, stopping at the first one that refuses to go.
    async fn delete(&self) -> Result<()> {
        let locked = self
            .locked_files
            .iter()
            .map(|file| (&self.locked_folder, file));
        let declared = self.declared_files.iter().map(|file| (&self.folder, file));
        for (root, file) in locked.chain(declared) {
            delete_file_and_empty_folders(root, file).await?;
        }
        if self.locked_folder != self.folder {
            let _ = tokio::fs::remove_dir(&self.locked_folder).await;
        }
        Ok(())
    }
}

/// Removes `name` from a lockfile, deleting the file when it was the only entry.
pub async fn drop_lock_entry(
    name: &str,
    mut lockfile: Lockfile,
    lockfile_path: &Path,
    folder: &Path,
) -> Result<()> {
    if lockfile.len() == 1 {
        tokio::fs::remove_file(lockfile_path)
            .await
            .map_err(|source| VendorError::DeleteFailed {
                path: lockfile_path.to_path_buf(),
                source,
            })?;
        let _ = tokio::fs::remove_dir(folder).await;
        return Ok(());
    }
    lockfile.shift_remove(name);

    // The reference writes this one without a trailing newline.
    write_string(lockfile_path, &to_json(&lockfile)?).await
}
