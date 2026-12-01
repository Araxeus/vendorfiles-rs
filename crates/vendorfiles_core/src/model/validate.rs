//! Checks that a raw dependency entry can be installed.

use super::files::{
    FileEntry, FileTarget, asset_pattern_problem, entry_inputs, expand_url_files, is_url_input,
    repeated_input, target_uses_version,
};
use super::latest::validate_find;
use super::raw::RawDependency;
use super::{HashVersionFile, Placement};
use crate::error::{Result, VendorError};
use crate::lockfile::{config_files_to_lock_files, flat_files};
use crate::selection::{Member, Selections, is_selection};
use crate::template::{expand_url, is_github_url, is_http_url, is_release_path, uses_version};
use crate::url_source::is_git_url;
use crate::url_source::page::VersionSelector;

impl RawDependency {
    /// Checks that fonts land where the system looks for them. Windows loads a font from any
    /// folder, while Linux and macOS read only the user font folder.
    pub(super) fn validate_fonts(&self, name: &str, placement: &Placement) -> Result<()> {
        if placement.is_fonts() && self.vendor_folder.is_some() && !cfg!(windows) {
            return Err(VendorError::FontFolderMoved {
                name: name.to_owned(),
            });
        }
        Ok(())
    }

    /// Checks that `bin` names files to link without replacing any the dependency writes.
    pub(super) fn validate_bin(&self, name: &str, placement: &Placement) -> Result<()> {
        let bin = placement.bin();
        if bin.is_empty() {
            return Ok(());
        }
        let outputs = flat_files(&config_files_to_lock_files(
            self.files.as_deref().unwrap_or_default(),
            "",
        ));
        crate::bin_links::check(name, bin, &outputs)
    }

    /// Checks that an installer entry downloads exactly one file, the one that runs.
    pub(super) fn validate_installer(
        name: &str,
        files: &[FileEntry],
        placement: &Placement,
    ) -> Result<()> {
        let Placement::Installer(options) = placement else {
            return Ok(());
        };
        if options.kind == Some(crate::installer::InstallerKind::Package)
            && (!options.args.is_empty() || options.scope.is_some() || options.relaunch.is_some())
        {
            return Err(VendorError::PackageOptions {
                name: name.to_owned(),
            });
        }
        let files = config_files_to_lock_files(files, "");
        let count = flat_files(&files).len();
        if count == 1 {
            Ok(())
        } else {
            Err(VendorError::InstallerNeedsOneFile {
                name: name.to_owned(),
                count,
            })
        }
    }

    /// Validates the fields needed to sync a dependency.
    ///
    /// # Errors
    ///
    /// Returns the `Invalid*Key` variant naming the offending config key.
    pub fn validate(&self, name: &str) -> Result<()> {
        self.validated_placement(name).map(drop)
    }

    pub(super) fn validated_placement(&self, name: &str) -> Result<Placement> {
        if let Some(input) = repeated_input(self.files.as_deref().unwrap_or_default()) {
            return Err(VendorError::RepeatedFile {
                name: name.to_owned(),
                input: input.to_owned(),
            });
        }
        let placement = self.placement(name)?;
        self.validate_bin(name, &placement)?;
        self.validate_fonts(name, &placement)?;
        if let Some(url) = &self.url {
            if self.repository.is_some() {
                return Err(VendorError::RepositoryAndUrl {
                    name: name.to_owned(),
                });
            }
            self.validate_url(name, url, &placement)?;
            return Ok(placement);
        }
        if !self.repository.as_deref().is_some_and(is_github_url) {
            return Err(VendorError::InvalidRepositoryKey {
                name: name.to_owned(),
            });
        }
        if self.files.as_ref().is_none_or(Vec::is_empty) {
            return Err(VendorError::InvalidFilesKey {
                name: name.to_owned(),
            });
        }
        let files = self.files.as_deref().unwrap_or_default();
        Self::validate_selections(name, files, true, &placement)?;
        if let Some(key) = files
            .iter()
            .flat_map(entry_inputs)
            .find(|input| input.ends_with('/') && is_release_path(input))
        {
            return Err(VendorError::InvalidSelection {
                name: name.to_owned(),
                key: key.to_owned(),
                reason: "is a folder inside a release, which vendor cannot list yet".to_owned(),
            });
        }
        if let Some((key, reason)) = files.iter().find_map(asset_pattern_problem) {
            return Err(VendorError::InvalidSelection {
                name: name.to_owned(),
                key: key.to_owned(),
                reason,
            });
        }
        if matches!(self.hash_version_file, Some(HashVersionFile::Flag(true)))
            && files
                .first()
                .is_none_or(|first| entry_inputs(first).next().is_none_or(is_selection))
        {
            return Err(VendorError::HashVersionFileNeedsFile {
                name: name.to_owned(),
            });
        }
        // `fancy_regex`, not `regex`: users write JavaScript patterns, which may use
        // lookaround (the reference README suggests `^v(?!.*-(?:alpha|beta)).*`).
        if let Some(regex) = self.release_regex.as_deref()
            && !regex.is_empty()
            && fancy_regex::Regex::new(regex).is_err()
        {
            return Err(VendorError::InvalidReleaseRegexKey {
                name: name.to_owned(),
            });
        }
        if self.latest.is_some() {
            return Err(VendorError::KeyNeedsOtherMode {
                name: name.to_owned(),
                key: "latest",
                needs: "url",
            });
        }
        Self::validate_installer(name, files, &placement)?;
        Ok(placement)
    }

    /// The checks for a `url` dependency, whose files are URLs rather than repository paths.
    pub(super) fn validate_url(&self, name: &str, url: &str, placement: &Placement) -> Result<()> {
        let name = || name.to_owned();
        if !is_http_url(url) {
            return Err(VendorError::InvalidUrlKey { name: name() });
        }
        let (files, mentions_version) = self.checked_url_files(&name(), url)?;
        let hashes = match &self.hash_version_file {
            None | Some(HashVersionFile::Flag(false)) => false,
            Some(HashVersionFile::Path(path)) => !path.is_empty(),
            Some(HashVersionFile::Flag(true)) => true,
        };
        let release_regex = self.release_regex.as_deref().is_some_and(|r| !r.is_empty());
        for (key, set) in [("hashVersionFile", hashes), ("releaseRegex", release_regex)] {
            if set {
                return Err(VendorError::KeyNeedsOtherMode {
                    name: name(),
                    key,
                    needs: "repository",
                });
            }
        }
        let latest = self.latest.clone().unwrap_or_default();
        // `{url}` is expanded first, so the version can come from the downloaded file itself.
        let version_url = latest.url.as_deref().map(|v| expand_url(v, url));
        if version_url.as_deref().is_some_and(|v| !is_http_url(v)) {
            return Err(VendorError::InvalidVersionUrlKey { name: name() });
        }
        if version_url.as_deref().is_some_and(uses_version) {
            return Err(VendorError::VersionUrlUsesVersion { name: name() });
        }
        if let Some(regex) = latest.regex.as_deref()
            && fancy_regex::Regex::new(regex).is_err()
        {
            return Err(VendorError::InvalidVersionRegexKey { name: name() });
        }
        if latest.regex.is_some() && version_url.is_none() {
            return Err(VendorError::RegexNeedsVersionUrl { name: name() });
        }
        if latest
            .selector
            .as_deref()
            .is_some_and(|selector| VersionSelector::parse(selector).is_none())
        {
            return Err(VendorError::InvalidVersionSelectorKey { name: name() });
        }
        if latest.selector.is_some() && latest.json.is_some() {
            return Err(VendorError::SelectorAndJsonPointer { name: name() });
        }
        let page_only = [
            ("selector", latest.selector.is_some()),
            ("json", latest.json.is_some()),
        ];
        if let Some((key, _)) = page_only.iter().find(|(_, set)| *set)
            && version_url.as_deref().is_none_or(is_git_url)
        {
            return Err(VendorError::KeyNeedsPage { name: name(), key });
        }

        validate_find(&name(), &latest, version_url.as_deref())?;

        let versioned =
            self.version.as_deref().is_some_and(|v| !v.is_empty()) || latest.url.is_some();
        if mentions_version && !versioned {
            return Err(VendorError::UrlNeedsVersion { name: name() });
        }
        Self::validate_selections(&name(), &files, false, placement)?;
        Self::validate_installer(&name(), &files, placement)
    }

    /// Checks the folders and patterns among `files`, which an installer cannot take.
    pub(super) fn validate_selections(
        name: &str,
        files: &[FileEntry],
        repository: bool,
        placement: &Placement,
    ) -> Result<()> {
        // The nested form is how the lockfile records a selection, not something to write.
        let lock_only = files.iter().any(|entry| {
            matches!(entry, FileEntry::Mapped(map)
                if map.values().any(|target| matches!(target, FileTarget::Selected(_))))
        });
        if lock_only {
            return Err(VendorError::InvalidFilesKey {
                name: name.to_owned(),
            });
        }
        // A stand-in version, since the real one may not be known yet. An empty one would turn a
        // folder named `{tag}/` into `/`.
        let chosen =
            Selections::of(files, "1.0.0", repository).map_err(|invalid| invalid.named(name))?;
        if matches!(placement, Placement::Installer(_)) {
            let archive_member = chosen.archives.iter().flat_map(|archive| {
                archive
                    .members
                    .iter()
                    .filter(|(_, member)| matches!(member, Member::Selected(_)))
                    .map(|(member, _)| member)
            });
            let selected = chosen
                .repo
                .iter()
                .map(|selection| &selection.key)
                .chain(archive_member)
                .next();
            if let Some(key) = selected {
                return Err(VendorError::InstallerSelects {
                    name: name.to_owned(),
                    key: key.clone(),
                });
            }
        }
        Ok(())
    }

    /// `files` of a `url` dependency in the full form, and whether they use the version.
    pub(super) fn checked_url_files(
        &self,
        name: &str,
        url: &str,
    ) -> Result<(Vec<FileEntry>, bool)> {
        let name = || name.to_owned();
        let Some(files) = self.files.clone().filter(|f| !f.is_empty()) else {
            return Err(VendorError::InvalidFilesKey { name: name() });
        };
        let inputs = || {
            files.iter().flat_map(|entry| match entry {
                FileEntry::Simple(input) => vec![input],
                FileEntry::Mapped(map) => map.keys().collect(),
            })
        };
        let files = match expand_url_files(&files, url) {
            Some(full) => full,
            // Names no URL, so it was meant as the short form.
            None if !inputs().any(|i| is_url_input(i, url) || i.starts_with("{release}")) => {
                return Err(VendorError::UrlFilesShortForm { name: name() });
            }
            None => files,
        };
        // The lockfile names every file before anything is downloaded, so each input needs an
        // explicit output name. A URL's last segment is often a version or a bare `download`.
        let mut mentions_version = uses_version(url);
        for entry in &files {
            let map = match entry {
                FileEntry::Simple(input) if !is_url_input(input, url) => {
                    return Err(VendorError::UrlFileNotUrl {
                        name: name(),
                        input: input.clone(),
                    });
                }
                FileEntry::Simple(input) => {
                    return Err(VendorError::UrlFileNeedsName {
                        name: name(),
                        input: input.clone(),
                    });
                }
                FileEntry::Mapped(map) => map,
            };
            for (input, target) in map {
                if !is_http_url(&expand_url(input, url)) {
                    return Err(VendorError::UrlFileNotUrl {
                        name: name(),
                        input: input.clone(),
                    });
                }
                mentions_version |= uses_version(input) || target_uses_version(target);
            }
        }
        Ok((files, mentions_version))
    }
}
