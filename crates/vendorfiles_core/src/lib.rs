//! `vendorfiles_core` - pull files from GitHub repositories and URLs and keep them up to date.
//!
//! This crate holds all behaviour; the `vendor` binary is a thin shell that owns the terminal
//! contract (help text, exit codes, the `ERROR:` prefix). Nothing here exits the process or
//! prints usage, which is what makes the operations testable in-process.
//!
//! This is the CLI's internal library. It is published only so `cargo install vendorfiles`
//! builds, follows the CLI's version, and makes no API stability promise: any release may
//! change or remove public items.
//!
//! ```no_run
//! # async fn run() -> Result<(), vendorfiles_core::VendorError> {
//! use vendorfiles_core::{GitHubClient, Session, SyncOptions, Workspace, auth};
//!
//! let workspace = Workspace::load(None).await?;
//! let github = GitHubClient::new(auth::resolve_token())?;
//! Session::new(github, workspace).sync(SyncOptions::default()).await
//! # }
//! ```

// `deny` rather than `forbid`: `installer::windows::shell` is allowed `unsafe` to call
// `ShellExecuteExW`, and `fonts::windows` to load fonts. Every other module stays free of it.
#![deny(unsafe_code)]
// `octocrab` and `reqwest` legitimately pull in overlapping minor versions of shared crates;
// nothing in this workspace can resolve that. Kept as `allow`, not `expect`: a dependency bump
// that happens to unify them should not fail the build.
#![allow(clippy::multiple_crate_versions)]

pub(crate) mod archive;
pub(crate) mod bin_links;
pub mod config;
pub mod error;
pub(crate) mod fonts;
pub mod fsx;
pub mod github;
pub mod installer;
pub(crate) mod lockfile;
pub mod model;
pub mod ops;
pub mod ownership;
pub mod progress;
pub mod registry;
pub(crate) mod remote_zip;
pub(crate) mod selection;
pub(crate) mod shortcuts;
pub mod template;
#[cfg(test)]
mod test_server;
pub mod trust;
pub mod ui;
pub(crate) mod url_source;

pub use config::{ConfigFile, ConfigFormat, Workspace};
pub use error::{Result, VendorError};
pub use github::{GitHubClient, auth};
pub use model::{
    Dependency, FileEntry, FileTarget, RawDependency, Repository, Source, VendorConfig,
};
pub use ops::{
    InstallOptions, InstallPlan, Mode, Output, PlannedDownload, Session, SyncOptions, UninstallPlan,
};

/// `bytes` as lowercase hex, for digests.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// The outcome of a task joined back from the runtime.
///
/// A panic inside the task resumes here, so it surfaces as the panic it was.
pub(crate) fn joined<T>(joined: std::result::Result<T, tokio::task::JoinError>) -> Result<T> {
    joined.map_err(|error| {
        if error.is_panic() {
            std::panic::resume_unwind(error.into_panic());
        }
        VendorError::TaskFailed
    })
}

/// Runs blocking work on the blocking pool and waits for it.
pub(crate) async fn blocking<T, F>(work: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    joined(tokio::task::spawn_blocking(work).await)
}

/// The version reported by `vendor --version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
