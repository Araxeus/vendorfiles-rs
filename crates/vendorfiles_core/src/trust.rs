//! Trust in a config that is not the user's own.
//!
//! Such a config may not run installers or write outside its folder until the user trusts it,
//! with `--trust` for one run or by answering the CLI's prompt. An answer is kept in each
//! dependency's [ownership record](crate::ownership) as a hash of what it covered. A later run
//! that needs the same goes ahead, and one that needs something else asks again, like after a
//! pull adds an outside path.

use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::model::Dependency;
use crate::ownership::Owner;

/// What one dependency needs trust for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub name: String,
    /// Where it writes outside the config's folder, sorted. A path inside another one is left
    /// out.
    pub outside: Vec<PathBuf>,
    /// Where its installer comes from, when it runs one.
    pub installer: Option<String>,
}

impl Need {
    /// What `dependency` needs trust for, given the paths it `writes`, or `None` when it needs
    /// none. `project` is the folder of its config.
    pub(crate) fn of(
        dependency: &Dependency,
        project: &Path,
        writes: impl IntoIterator<Item = PathBuf>,
    ) -> Option<Self> {
        let installer = dependency
            .installer
            .is_some()
            .then(|| dependency.repository.clone());
        let mut outside: Vec<PathBuf> = writes
            .into_iter()
            .filter(|path| installer.is_none() && !path.starts_with(project))
            .collect();
        outside.sort();
        outside.dedup();
        let all = outside.clone();
        outside.retain(|path| {
            !all.iter()
                .any(|other| other != path && path.starts_with(other))
        });
        (installer.is_some() || !outside.is_empty()).then(|| Self {
            name: dependency.name.clone(),
            outside,
            installer,
        })
    }

    /// A SHA-256 of everything this need covers, as its record keeps it.
    #[must_use]
    pub fn hash(&self) -> String {
        use sha2::{Digest, Sha256};

        let mut digest = Sha256::new();
        for path in &self.outside {
            digest.update(b"path\0");
            digest.update(path.as_os_str().as_encoded_bytes());
            digest.update([0]);
        }
        if let Some(source) = &self.installer {
            digest.update(b"installer\0");
            digest.update(source);
            digest.update([0]);
        }
        format!("{:x}", digest.finalize())
    }

    /// Whether the user trusted exactly this for the config at `config` before.
    pub(crate) fn is_recorded(&self, config: &Path) -> bool {
        Owner::new(config, &self.name)
            .is_ok_and(|owner| owner.load().trusted.is_some_and(|hash| hash == self.hash()))
    }
}

/// What a config needs trust for, across the dependencies one command installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustRequest {
    pub config: PathBuf,
    pub needs: Vec<Need>,
}

impl TrustRequest {
    /// Every path the config writes outside its folder.
    pub fn outside(&self) -> impl Iterator<Item = &Path> {
        self.needs
            .iter()
            .flat_map(|need| need.outside.iter().map(PathBuf::as_path))
    }

    /// The dependencies that run an installer.
    pub fn installers(&self) -> impl Iterator<Item = &str> {
        self.needs
            .iter()
            .filter(|need| need.installer.is_some())
            .map(|need| need.name.as_str())
    }

    /// Records that the user trusts all of this, so a later run that needs the same does not
    /// ask.
    ///
    /// # Errors
    ///
    /// An I/O error when an ownership record cannot be written.
    pub fn record(&self) -> Result<()> {
        for need in &self.needs {
            Owner::new(&self.config, &need.name)?
                .update(|record| record.trusted = Some(need.hash()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Need;
    use std::path::{Path, PathBuf};

    fn need(outside: &[&str]) -> Need {
        Need {
            name: "tool".to_owned(),
            outside: outside.iter().map(PathBuf::from).collect(),
            installer: None,
        }
    }

    #[test]
    fn a_need_lists_only_the_outermost_outside_paths() {
        let dependency = crate::model::RawDependency {
            url: Some("https://example.com/f.txt".to_owned()),
            files: Some(vec![]),
            ..Default::default()
        }
        .resolve("tool")
        .unwrap();
        let found = Need::of(
            &dependency,
            Path::new("/p"),
            ["/p/vendor", "/out", "/out/f.txt", "/else/g"].map(PathBuf::from),
        )
        .unwrap();
        assert_eq!(
            found.outside,
            [PathBuf::from("/else/g"), PathBuf::from("/out")]
        );
        assert!(Need::of(&dependency, Path::new("/p"), [PathBuf::from("/p/a")]).is_none());
    }

    #[test]
    fn a_changed_set_hashes_differently() {
        assert_eq!(need(&["/a"]).hash(), need(&["/a"]).hash());
        assert_ne!(need(&["/a"]).hash(), need(&["/a", "/b"]).hash());
    }
}
