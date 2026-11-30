//! Argument parsing.
//!
//! `clap` builds the typed command, but the observable contract belongs to Commander: help is
//! served from captured text, and parse failures are re-worded and always exit 1.

// `Option<Option<T>>` is how clap models an option whose value is itself optional
// (`-n` alone versus `-n name`), which Commander's `[name]` syntax requires.
#![expect(clippy::option_option)]

use clap::{Parser, Subcommand};

use crate::spec;

/// Parsed command line.
#[derive(Debug, Parser)]
#[command(
    name = "vendor",
    disable_help_flag = true,
    disable_version_flag = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Config file path, or a folder containing the config file.
    ///
    /// The value is required, unlike the reference's `[file/folder path]`: naming the option is
    /// only ever a request for a specific config, and an optional value would let `-c` swallow
    /// the next word after a command that takes names.
    #[arg(
        short = 'c',
        long = "config",
        num_args = 1,
        value_name = "file/folder path",
        global = true
    )]
    pub config: Option<String>,

    /// Print plain lines instead of animating a live display.
    ///
    /// Global, so it reads naturally either side of the subcommand. `-p` is why `--pr` no longer
    /// has a short form: a flag that means one thing everywhere is worth more than the one
    /// letter the reference spent on `update`'s only option.
    #[arg(short = 'p', long = "plain", global = true)]
    pub plain: bool,

    #[command(subcommand)]
    pub command: Command,
}

/// The subcommands, with the reference's aliases.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a config file.
    #[command(disable_help_flag = true)]
    Init {
        /// A format word (`toml`), a config file path, or the folder to create it in.
        #[arg(value_name = "format/path")]
        target: Option<String>,
        /// The `vendorFolder` to write.
        #[arg(long = "folder", value_name = "path")]
        folder: Option<String>,
        /// Use the defaults instead of asking.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },

    /// Sync all dependencies in the config file.
    #[command(alias = "s", disable_help_flag = true)]
    Sync {
        #[arg(short = 'f', long = "force")]
        force: bool,
        /// Print what syncing would do, without downloading or writing anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// With `--dry-run`, ask the network nothing.
        #[arg(long = "offline")]
        offline: bool,
        /// Run installers even though the config is not your own.
        #[arg(long = "allow-installers")]
        allow_installers: bool,
    },

    /// Update all/selected dependencies to their latest version.
    #[command(
        aliases = ["upgrade", "bump", "up", "u"],
        disable_help_flag = true
    )]
    Update {
        names: Vec<String>,
        #[arg(long = "pr")]
        pr: bool,
        /// Write the new versions to the config, and download and install nothing.
        #[arg(long = "no-install")]
        no_install: bool,
        /// Print the version changes as JSON.
        #[arg(long = "json")]
        json: bool,
        /// Print what updating would do, without downloading or writing anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// With `--dry-run`, ask the network nothing.
        #[arg(long = "offline")]
        offline: bool,
        /// Run installers even though the config is not your own.
        #[arg(long = "allow-installers")]
        allow_installers: bool,
    },

    /// List outdated dependencies.
    #[command(alias = "o", disable_help_flag = true)]
    Outdated {
        /// Print the newer versions as JSON.
        #[arg(long = "json")]
        json: bool,
    },

    /// Install dependencies.
    #[command(aliases = ["add", "i", "a"], disable_help_flag = true)]
    Install {
        /// One or more sources, each optionally pinning a version as `source@version`.
        ///
        /// The reference took the version as a second operand; splitting it off the source is
        /// what lets every operand be a source. `crate::source` does that splitting.
        #[arg(
            value_name = "url/name",
            num_args = 1..,
            required_unless_present = "list"
        )]
        sources: Vec<String>,
        #[arg(short = 'n', long = "name", num_args = 0..=1, value_name = "name")]
        name: Option<Option<String>>,
        #[arg(short = 'f', long = "files", num_args = 1.., value_name = "files")]
        files: Option<Vec<String>>,
        /// Re-check the program registry rather than trusting the cached copy.
        #[arg(long = "refresh")]
        refresh: bool,
        /// Print the entry that would be added, without downloading or writing anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// With `--dry-run`, skip the GitHub lookups and report only what the config says.
        #[arg(long = "offline")]
        offline: bool,
        /// List the programs installable by name instead, as `vendor search` does. Any sources
        /// given become the search terms.
        #[arg(long = "list")]
        list: bool,
        /// Run installers even though the config is not your own.
        #[arg(long = "allow-installers")]
        allow_installers: bool,
    },

    /// Search the programs `install` knows by name.
    #[command(alias = "find", disable_help_flag = true)]
    Search {
        /// Words to match against names, aliases and descriptions. None lists every program.
        #[arg(value_name = "terms")]
        terms: Vec<String>,
        /// Re-check the program registry rather than trusting the cached copy.
        #[arg(long = "refresh")]
        refresh: bool,
    },

    /// Uninstall the named dependencies.
    #[command(
        aliases = ["remove", "delete", "del", "rm"],
        disable_help_flag = true
    )]
    Uninstall {
        names: Vec<String>,
        /// Only take them out of the config and lockfile, leaving files and programs in place.
        #[arg(long)]
        keep: bool,
        /// Print what uninstalling would do, without deleting or writing anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },

    /// List the dependencies in the config file.
    #[command(alias = "ls", disable_help_flag = true)]
    List,

    /// Print the resolved config file path, or act on the file.
    #[command(alias = "cfg", disable_help_flag = true)]
    Config {
        /// Absent means "print the path": the bare command is the one every shell can compose
        /// with, so it is what `config` does on its own rather than a help screen.
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },

    /// Login to GitHub to increase rate limit.
    #[command(alias = "auth", disable_help_flag = true)]
    Login { token: Option<String> },

    /// Remove the stored GitHub token.
    #[command(disable_help_flag = true)]
    Logout,

    /// Print a completion script for a shell.
    #[command(disable_help_flag = true)]
    Completions {
        /// Taken as a plain string and parsed by hand: clap's own rejection of an unknown value
        /// would arrive through the Commander error mapping, which has no wording for it.
        #[arg(value_name = "shell")]
        shell: String,
    },
}

/// The flags that change how a command runs, read off whichever command carries them.
#[derive(Debug, Clone, Copy, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one field per command-line flag"
)]
pub struct RunFlags {
    pub dry_run: bool,
    pub offline: bool,
    pub refresh: bool,
    pub json: bool,
    pub pr: bool,
    pub no_install: bool,
    /// Run installers even though the config is not the user's own.
    pub allow_installers: bool,
    /// `update` was given names, so it is not a whole-project run.
    pub named: bool,
}

impl RunFlags {
    /// Why these flags cannot be honoured together, if they cannot.
    #[must_use]
    pub const fn misuse(self) -> Option<&'static str> {
        if self.offline && !self.dry_run {
            Some("--offline only works with --dry-run, since a real run has to download")
        } else if self.offline && self.refresh {
            Some(
                "--refresh re-checks the registry over the network, so it can't be combined with --offline",
            )
        } else if self.pr && self.dry_run {
            Some("--pr reports what an update changed, so it can't be combined with --dry-run")
        } else if self.json && self.dry_run {
            Some("--json reports what an update changed, so it can't be combined with --dry-run")
        } else if self.no_install && self.dry_run {
            Some("--no-install writes the config, so it can't be combined with --dry-run")
        } else if self.pr && self.json {
            Some("--pr and --json both write the summary, so use one of them")
        } else if self.pr && self.named {
            Some("--pr summarises a whole-project update, so it can't be combined with names")
        } else {
            None
        }
    }
}

impl Command {
    /// Why the options given cannot be honoured together, if they cannot.
    #[must_use]
    pub const fn misuse(&self) -> Option<&'static str> {
        if let Self::Install {
            list: true,
            ref name,
            ref files,
            dry_run,
            offline,
            allow_installers,
            ..
        } = *self
            && (name.is_some() || files.is_some() || dry_run || offline || allow_installers)
        {
            return Some(
                "--list only searches the registry, so it takes no -n, -f, --dry-run, --offline or --allow-installers",
            );
        }
        self.flags().misuse()
    }

    /// The run flags this command was given.
    #[must_use]
    pub const fn flags(&self) -> RunFlags {
        const NONE: RunFlags = RunFlags {
            dry_run: false,
            offline: false,
            refresh: false,
            json: false,
            pr: false,
            no_install: false,
            allow_installers: false,
            named: false,
        };
        match *self {
            Self::Sync {
                dry_run,
                offline,
                allow_installers,
                ..
            } => RunFlags {
                dry_run,
                offline,
                allow_installers,
                ..NONE
            },
            Self::Update {
                ref names,
                pr,
                no_install,
                json,
                dry_run,
                offline,
                allow_installers,
            } => RunFlags {
                dry_run,
                offline,
                json,
                pr,
                no_install,
                allow_installers,
                named: !names.is_empty(),
                ..NONE
            },
            Self::Outdated { json } => RunFlags { json, ..NONE },
            Self::Install {
                refresh,
                dry_run,
                offline,
                allow_installers,
                ..
            } => RunFlags {
                dry_run,
                offline,
                refresh,
                allow_installers,
                ..NONE
            },
            Self::Uninstall { dry_run, .. } => RunFlags { dry_run, ..NONE },
            Self::Search { refresh, .. } => RunFlags { refresh, ..NONE },
            _ => NONE,
        }
    }
}

/// What `vendor config` was asked to do beyond naming the file.
#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Open the config file in an editor.
    #[command(disable_help_flag = true)]
    Edit {
        /// The editor command, which may carry its own arguments (`"code --wait"`).
        editor: Option<String>,
    },

    /// List the dependencies in the config file.
    #[command(alias = "ls", disable_help_flag = true)]
    List,
}

/// Index of the first token that is not a root option or one of its values.
///
/// That token is where the subcommand goes, whether or not it names a real one.
#[must_use]
pub fn first_operand(args: &[String]) -> Option<usize> {
    let mut index = 0;
    while index < args.len() {
        let token = &args[index];
        if token == "--" {
            index += 1;
            continue;
        }
        if spec::is_option_like(token) {
            let takes_value = !token.contains('=')
                && spec::ROOT_OPTIONS.iter().any(|option| {
                    (option.long == token
                        || option
                            .short
                            .is_some_and(|s| token.len() == 2 && token.ends_with(s)))
                        && option.arity != spec::Arity::None
                });
            index += 1;
            if takes_value
                && args
                    .get(index)
                    .is_some_and(|next| !spec::is_option_like(next))
            {
                index += 1;
            }
            continue;
        }
        return Some(index);
    }
    None
}

/// Resolves the subcommand named in argv, if it names a known one.
#[must_use]
pub fn locate_command(args: &[String]) -> Option<(usize, &'static spec::CommandSpec)> {
    let index = first_operand(args)?;
    spec::find(&args[index]).map(|command| (index, command))
}

/// Rewrites a `clap` failure into Commander's wording.
#[must_use]
pub fn commander_message(error: &clap::Error, args: &[String]) -> String {
    use clap::error::{ContextKind, ErrorKind};

    let context = |kind: ContextKind| {
        error.get(kind).map(|value| {
            value
                .to_string()
                // `<url/name>...` is how clap renders a variadic positional; Commander reports
                // the name alone, so the repetition marker comes off before the brackets do.
                .trim_end_matches("...")
                .trim_matches(|c| matches!(c, '<' | '>' | '[' | ']'))
                .to_owned()
        })
    };

    match error.kind() {
        ErrorKind::InvalidSubcommand => context(ContextKind::InvalidSubcommand)
            .map_or_else(fallback_usage, |name| format!("unknown command '{name}'")),

        ErrorKind::UnknownArgument | ErrorKind::TooManyValues => {
            let Some(token) = context(ContextKind::InvalidArg) else {
                return fallback_usage();
            };
            if token.starts_with('-') {
                return format!("unknown option '{token}'");
            }
            match locate_command(args) {
                Some((index, command)) => {
                    let provided = command.count_operands(&args[index + 1..]);
                    let expected = command.max_operands.unwrap_or(provided);
                    format!(
                        "too many arguments for '{}'. Expected {expected} arguments but got {provided}.",
                        command.name
                    )
                }
                None => format!("unknown command '{token}'"),
            }
        }

        ErrorKind::MissingRequiredArgument => {
            context(ContextKind::InvalidArg).map_or_else(fallback_usage, |names| {
                // clap reports every missing argument; Commander names only the first.
                let first = names
                    .lines()
                    .next()
                    .unwrap_or(&names)
                    .trim_end_matches("...")
                    .trim_matches(|c| matches!(c, '<' | '>' | '[' | ']'));
                format!("missing required argument '{first}'")
            })
        }

        ErrorKind::InvalidValue | ErrorKind::TooFewValues | ErrorKind::NoEquals => {
            let id = context(ContextKind::InvalidArg).unwrap_or_default();
            let command = locate_command(args).map(|(_, command)| command);
            let key = id
                .split_whitespace()
                .next()
                .unwrap_or(&id)
                .trim_start_matches('-');
            spec::option_display(command, key).map_or_else(fallback_usage, |display| {
                format!("option '{display}' argument missing")
            })
        }

        _ => fallback_usage(),
    }
}

fn fallback_usage() -> String {
    "invalid arguments".to_owned()
}
