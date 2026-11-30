//! Errors only the command line raises, about how a command was typed.
//!
//! [`Display`](std::fmt::Display) is the message printed after `ERROR: `.

/// A command-line request that cannot be carried out as typed.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error("Invalid GitHub URL \"{0}\"")]
    InvalidGitHubUrlQuoted(String),

    #[error("you must provide files to install with -f or --files <files...>")]
    MissingFilesOption,

    #[error(
        "'{typed}' {why}, so vendor searched GitHub and found {repository}. Name the release files to download from it with -f or --files <files...>"
    )]
    SearchedRepositoryNeedsFiles {
        typed: String,
        why: &'static str,
        repository: String,
    },

    #[error(
        "{repository} is already vendored as '{name}'. {advice}, or pass -n <name> to add a second entry"
    )]
    AlreadyVendored {
        repository: String,
        name: String,
        advice: String,
    },

    #[error(
        "'{name}' already vendors {held}. Pass -n <name> to add {repository} under another name"
    )]
    NameTaken {
        name: String,
        held: String,
        repository: String,
    },

    #[error("'{name}' is already an alias of '{owner}', so it can't name another dependency")]
    NameIsAlias { name: String, owner: String },

    #[error("{0} describes one dependency, so it cannot be used with more than one source")]
    SingleSourceOption(&'static str),

    #[error("'{version}' looks like a version, not a source. Did you mean '{suggestion}'?")]
    VersionAsSource { version: String, suggestion: String },
}
