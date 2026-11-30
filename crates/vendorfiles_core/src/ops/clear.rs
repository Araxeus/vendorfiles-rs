//! Clearing what a dependency's previous install left, before the new one downloads.

use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::fsx::{self, anchor, delete_file_and_empty_folders};
use crate::lockfile::{delete_root, literal_outputs, mark_pending, saved_folder};
use crate::ops::expand::Planned;
use crate::ops::install::{Prepared, anchored, blame, lock_files};

/// Deletes what the previous install left behind, per the lockfile.
///
/// Kept apart from [`download`](super::fetch::download) and run for every dependency *before* any download starts:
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
        let fallback = if prepared.dependency.placement.is_fonts() {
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

/// The files the previous install left that clearing it deletes, relative to the folder it went
/// to, which comes first: every output its lock entry records but those in `keep`.
///
/// The lockfile never authorises a delete outside the folder it describes: a file it records
/// elsewhere goes only when the config declares it too. See [`delete_root`].
pub(super) fn removals(
    prepared: &Prepared,
    keep: &std::collections::HashSet<String>,
) -> Option<(PathBuf, Vec<String>)> {
    let locked = prepared.previous.as_ref()?;
    let folder = prepared.folder.as_path();
    let lock_dir = prepared
        .lockfile_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let old_folder = delete_root(
        lock_dir,
        locked,
        folder,
        prepared.project(),
        prepared.trusted,
    )?;
    let declared: std::collections::HashSet<PathBuf> =
        literal_outputs(&prepared.dependency.files, &prepared.version)
            .iter()
            .map(|file| anchor(folder, file))
            .collect();
    let files = locked
        .outputs()
        .into_iter()
        .filter(|file| {
            let path = anchor(&old_folder, file.as_str());
            !keep.contains(file)
                && (path.starts_with(&old_folder) || declared.contains(&path))
                // `symlink_metadata`, so a link whose target is gone is still removed.
                && std::fs::symlink_metadata(&path).is_ok()
                // The running binary cannot be deleted while it runs - on Windows the attempt
                // fails outright - and it does not need to be: the download that follows
                // replaces it in place.
                && !fsx::is_running_executable(&path)
        })
        .collect();
    Some((old_folder, files))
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
    let Some((old_folder, files)) = removals(prepared, kept) else {
        return Ok(());
    };
    for file in files {
        delete_file_and_empty_folders(&old_folder, &file).await?;
    }
    if old_folder != prepared.folder {
        // Best-effort: only removes the abandoned folder when nothing else is in it.
        let _ = tokio::fs::remove_dir(&old_folder).await;
    }
    Ok(())
}
