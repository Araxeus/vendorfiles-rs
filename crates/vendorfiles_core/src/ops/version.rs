//! Deciding which version a dependency should be at, and whether anything must change.

use std::path::Path;

use crate::error::{Result, VendorError};
use crate::fsx::anchor;
use crate::installer;
use crate::lockfile::{
    VendorLock, expanded_lock, flat_files, locked_matches, read_lockfile, saved_folder,
};
use crate::model::{Dependency, Placement, Repository, Source};
use crate::ops::Session;
use crate::url_source::latest;

/// Whether a failed release lookup means the repository simply has no release.
///
/// A `404` does, and so does a `releaseRegex` that matched nothing - both are answers rather
/// than failures. Everything else is the absence of an answer, whether GitHub sent the refusal
/// itself (`401`, an exhausted quota, a `503`) or the request never arrived at all (a dropped
/// connection), and none of it says anything about which releases exist.
const fn means_no_release(error: &VendorError) -> bool {
    matches!(
        error,
        VendorError::RequestFailed { status: 404, .. } | VendorError::NoMatchingRelease { .. }
    )
}

impl Session {
    /// Resolves the version to install.
    ///
    /// With `hashVersionFile` this is the tracked file's latest commit SHA; otherwise it is
    /// the latest release tag. A repository with no usable release yields an empty string -
    /// except under `outdated`, where the reference treats it as fatal.
    ///
    /// A deliberate divergence: the reference catches *every* failure of the release lookup
    /// here, so a refused token yields the same empty version as a repository that genuinely
    /// has no release, and the run goes on to blame a version. Only a real answer - see
    /// [`means_no_release`] - counts as one; everything else is returned as the failure it is.
    pub(crate) async fn resolve_new_version(
        &self,
        dependency: &Dependency,
        show_outdated_only: bool,
    ) -> Result<String> {
        let repo = match &dependency.source {
            Source::GitHub(repo) => repo,
            // Without a `latest` the dependency is unversioned: the configured version
            // stands, and an empty one means "install once".
            Source::Url(source) => {
                let Some(found) = latest(self.github.http(), source).await? else {
                    return Ok(dependency.version.clone().unwrap_or_default());
                };
                let version = found.version.clone();
                self.found
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(dependency.name.clone(), found);
                return Ok(version);
            }
        };
        if let Some(path) = dependency.hash_version_target()? {
            let error = match self.github.file_commit_sha(repo, &path).await {
                Ok(sha) => return Ok(sha),
                Err(error) => {
                    self.unless_repository_missing(dependency, repo, error)
                        .await
                }
            };
            return Err(match error {
                missing @ VendorError::RepositoryNotFound { .. } => missing,
                source => VendorError::CommitShaLookup {
                    path,
                    source: Box::new(source),
                },
            });
        }

        match self
            .github
            .latest_release(repo, dependency.release_regex.as_deref())
            .await
        {
            Ok(release) => Ok(release.tag_name.clone()),
            // A repository with no release to find is the case the two arms below are for. A
            // request that *failed* is not that, and reporting it as "could not find a version"
            // buries the reason - a refused token, an exhausted quota - under a sentence about
            // versions. Those are reported as themselves.
            Err(error) if !means_no_release(&error) => Err(error),
            Err(error) if show_outdated_only => Err(
                match self
                    .unless_repository_missing(dependency, repo, error)
                    .await
                {
                    missing @ VendorError::RepositoryNotFound { .. } => missing,
                    _ => VendorError::NoVersionFound(dependency.name.clone()),
                },
            ),
            // An install reports a missing repository once its downloads fail, so a repository
            // without releases costs no extra request here.
            Err(_) => Ok(String::new()),
        }
    }

    /// Gives a `url` dependency the values its lookup finds with `version`.
    ///
    /// They come from this run's lookup, then from the lockfile, which keeps what the last
    /// install found. Without either, the lookup runs now, and its values count only when it
    /// finds the same version.
    pub(crate) async fn attach_values(
        &self,
        dependency: &mut Dependency,
        version: &str,
    ) -> Result<()> {
        let name = dependency.name.clone();
        let folder = self
            .workspace
            .dependency_folder(dependency.folder_key(), &name);
        let Source::Url(source) = &mut dependency.source else {
            return Ok(());
        };
        if version.is_empty() || !source.finds_values() {
            return Ok(());
        }
        let cached = self
            .found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&name)
            .filter(|found| found.version == version)
            .map(|found| found.values.clone());
        if let Some(values) = cached {
            source.values = values;
            return Ok(());
        }
        let lockfile_path = self.workspace.lockfile_path(&folder);
        if let Ok(lockfile) = read_lockfile(&lockfile_path).await
            && let Some(locked) = lockfile.get(&name).filter(|locked| {
                locked.version == version
                    && locked.url.as_deref() == Some(source.url.as_str())
                    && source.has_values(&locked.values)
            })
        {
            source.values.clone_from(&locked.values);
            return Ok(());
        }
        match latest(self.github.http(), source).await? {
            Some(found) if found.version == version => {
                source.values = found.values;
                Ok(())
            }
            found => Err(VendorError::ValuesNotFound {
                name,
                version: version.to_owned(),
                latest: found.map(|found| found.version).unwrap_or_default(),
            }),
        }
    }

    /// Turns a `404` into [`VendorError::RepositoryNotFound`] when the repository itself is
    /// what GitHub cannot find.
    ///
    /// A private repository answers `404` to a token that cannot read it, so a missing release
    /// or commit is often a missing repository. Telling them apart costs one request, and this
    /// runs only after a lookup has already failed.
    async fn unless_repository_missing(
        &self,
        dependency: &Dependency,
        repo: &Repository,
        error: VendorError,
    ) -> VendorError {
        if !matches!(error, VendorError::RequestFailed { status: 404, .. }) {
            return error;
        }
        if self.github.repository_exists(repo).await == Some(false) {
            return VendorError::RepositoryNotFound {
                repository: dependency.repository.clone(),
            };
        }
        error
    }

    /// Whether the dependency folder is out of step with what is being installed.
    ///
    /// Any inconsistency - missing lockfile, an unfinished install, version drift, a file that
    /// vanished, a changed `files` declaration - means "yes". Every failure path is also "yes",
    /// matching the reference's blanket `catch`.
    ///
    /// `locked` is the dependency's entry in the lockfile at `lockfile_path`, if it has one.
    pub(crate) fn needs_update(
        &self,
        dependency: &Dependency,
        locked: Option<&VendorLock>,
        lockfile_path: &Path,
        folder: &Path,
        new_version: &str,
    ) -> bool {
        let Some(locked) = locked.filter(|locked| !locked.pending) else {
            return true;
        };
        if locked.version != new_version {
            return true;
        }
        // A rebuild publishes a new file at the same version, like GIMP's `-setup-2`.
        if let Source::Url(source) = &dependency.source
            && source.values != locked.values
        {
            return true;
        }
        // A changed `url` or repository downloads from somewhere else, even at the same version.
        if dependency.is_url() && locked.url.as_deref() != Some(dependency.repository.as_str()) {
            return true;
        }
        let unslashed = |repository: &str| repository.trim_end_matches('/').to_owned();
        if !dependency.is_url()
            && locked.repository.as_deref().map(unslashed)
                != Some(unslashed(&dependency.repository))
        {
            return true;
        }
        // Only `singleLockfile` records a location; there it is what tells a moved dependency
        // from an unchanged one.
        if self.workspace.config.single_lockfile.is_some() {
            let lock_dir = lockfile_path.parent().unwrap_or_else(|| Path::new("."));
            if saved_folder(lock_dir, locked).as_deref() != Some(folder) {
                return true;
            }
        }
        // An installer keeps no files. It is in place while the program it installed is, so one
        // removed through Settings is installed again.
        if let Placement::Installer(_) = dependency.placement {
            let present = locked.installed.as_ref().is_some_and(installer::is_present);
            return !locked.files.is_empty() || !present;
        }
        // Folders and patterns are checked against what they matched at install, re-rendered through
        // the current destinations. A changed destination renders differently and reinstalls.
        let Ok(selections) = dependency.selections(new_version) else {
            return true;
        };
        let Some(matched) = locked_matches(&selections, locked) else {
            return true;
        };
        let Ok(files) = expanded_lock(
            &dependency.name,
            &dependency.files,
            &selections,
            &matched,
            new_version,
        ) else {
            return true;
        };
        #[cfg(windows)]
        if dependency.placement.is_fonts()
            && !crate::fonts::are_registered(&dependency.name, folder, &files)
        {
            return true;
        }
        let links = dependency.links();
        // A shortcut is added, dropped or renamed. One the user deleted stays deleted until
        // `--force`.
        let shortcuts = dependency.placement.shortcuts();
        if crate::shortcuts::names(&dependency.name, shortcuts) != locked.shortcuts
            || crate::shortcuts::targets(shortcuts) != locked.shortcut_targets
        {
            return true;
        }
        files != locked.files
            || flat_files(&files)
                .iter()
                .any(|file| !anchor(folder, file.as_str()).exists())
            || links.iter().map(|link| &link.file).ne(locked.bin.iter())
            || links
                .iter()
                .any(|link| !crate::bin_links::is_in_place(folder, link))
    }
}

#[cfg(test)]
mod tests {
    use super::means_no_release;
    use crate::error::VendorError;

    #[test]
    fn only_a_real_answer_counts_as_the_repository_having_no_release() {
        // What GitHub actually says when there is nothing to find.
        assert!(means_no_release(&VendorError::RequestFailed {
            status: 404,
            message: "Not Found".to_owned(),
        }));
        assert!(means_no_release(&VendorError::NoMatchingRelease {
            regex: "^v".to_owned(),
            owner: "o".to_owned(),
            repo: "r".to_owned(),
            searched: 0,
        }));

        // Failures, every one of which used to come back as "could not find a version" and
        // bury its own reason. This is the guard that stopped a bad GITHUB_TOKEN doing that.
        for failure in [
            VendorError::BadCredentials,
            VendorError::RateLimited(String::new()),
            VendorError::RequestFailed {
                status: 401,
                message: String::new(),
            },
            VendorError::RequestFailed {
                status: 403,
                message: "Resource protected by organization SAML enforcement".to_owned(),
            },
            VendorError::RequestFailed {
                status: 503,
                message: String::new(),
            },
            VendorError::Http("connection reset".to_owned()),
        ] {
            assert!(
                !means_no_release(&failure),
                "{failure} would be reported as a missing release"
            );
        }
    }
}
