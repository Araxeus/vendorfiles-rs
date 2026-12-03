//! The commands: `sync`, `install`, `uninstall`, and the version logic they share.

mod clear;
mod expand;
pub(crate) mod fetch;
pub mod install;
mod installer_run;
mod place;
pub mod plan;
mod prune;
mod report;
mod sync;
pub(crate) mod uninstall;
mod version;

use std::sync::Arc;

use crate::config::Workspace;
use crate::error::Result;
use crate::github::GitHubClient;
use crate::progress::Reporter;

pub use install::{InstallOptions, Mode};
pub use plan::{InstallPlan, PlannedDownload, PlannedInstaller};
pub use sync::SyncOptions;
pub use uninstall::UninstallPlan;

/// A command run: the loaded workspace plus the GitHub client acting on it.
///
/// This is the top of the ownership tree. The workspace is owned outright and only ever
/// touched through `&mut self`, which is what serialises config writes. The client sits behind
/// an [`Arc`] so download work can be handed to independent tasks - the one place the tool
/// needs shared ownership rather than a borrow.
#[derive(Debug)]
pub struct Session {
    command_lock: Option<std::fs::File>,
    pub github: Arc<GitHubClient>,
    pub workspace: Workspace,
    /// The live display. Animates only when stderr is a terminal, so piped runs still emit
    /// plain, ordered lines.
    pub progress: Arc<Reporter>,
    /// Whether `installer` dependencies may run. On by default only for the user's own config.
    pub trust: bool,
    /// What each `url` dependency's lookup found this run, by name, so the values that came with
    /// a version need no second request.
    pub(crate) found: std::sync::Mutex<std::collections::HashMap<String, crate::url_source::Found>>,
    /// What the caller prints once the run ends.
    pub output: Output,
    /// Version moves this run made or found, in config order.
    pub changes: Vec<Change>,
}

/// What a run's caller prints once the run ends, besides the progress rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Output {
    /// Rows and messages for a person.
    #[default]
    Human,
    /// The changes as JSON. Each change carries its release link and date.
    Json,
    /// The changes as a pull request body.
    Pr,
}

/// One dependency whose version moved, or would move.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Change {
    pub name: String,
    /// The repository or `url` the dependency comes from.
    pub source: String,
    /// Where a person can look the dependency up.
    #[serde(skip)]
    pub link: String,
    /// The version in the config before the run. `None` for a new dependency.
    pub from: Option<String>,
    pub to: String,
    /// The GitHub release page for `to`, when there is one.
    pub release_url: Option<String>,
    /// When that release was published, in RFC 3339.
    pub published_at: Option<String>,
}

impl Session {
    /// Holds the config across name resolution and all mutations in a CLI command.
    ///
    /// # Errors
    /// Returns the lock or config read error.
    pub async fn begin_mutation(&mut self) -> Result<()> {
        if self.command_lock.is_none() {
            self.command_lock = self.lock_mutation().await?;
        }
        Ok(())
    }

    async fn lock_mutation(&mut self) -> Result<Option<std::fs::File>> {
        if self.command_lock.is_some() {
            return Ok(None);
        }
        let guard = self.workspace.lock().await?;
        self.workspace.reload().await?;
        Ok(Some(guard))
    }

    /// Pairs a workspace with a client, detecting whether to animate progress.
    #[must_use]
    pub fn new(github: GitHubClient, workspace: Workspace) -> Self {
        Self::with_reporter(github, workspace, Reporter::detect())
    }

    /// Pairs a workspace with a client and an explicit display.
    #[must_use]
    pub fn with_reporter(github: GitHubClient, workspace: Workspace, progress: Reporter) -> Self {
        Self {
            command_lock: None,
            github: Arc::new(github),
            trust: workspace.file.settings.personal,
            workspace,
            progress: Arc::new(progress),
            found: std::sync::Mutex::default(),
            output: Output::Human,
            changes: Vec::new(),
        }
    }
}

/// Result of resolving what a dependency's version *should* be.
#[derive(Debug, Clone)]
pub struct VersionDecision {
    /// The version to install; empty when no release could be resolved.
    pub version: String,
    /// Whether anything needs to be written.
    pub needs_update: bool,
}

pub(crate) type OpResult = Result<Option<String>>;
