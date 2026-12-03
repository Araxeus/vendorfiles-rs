//! The command grammar, described once and used for help lookup, operand counting and error
//! wording.
//!
//! `clap` does the real parsing; this table exists because the CLI's observable contract is
//! Commander's, and reproducing Commander's help routing and error text needs to know the
//! shape of each command before `clap` gets a chance to reject it.

/// How many values an option consumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arity {
    /// A boolean flag.
    None,
    /// `[value]` - takes the next token unless it looks like an option.
    Optional,
    /// `<value...>` - takes every following token until one looks like an option.
    Many,
}

/// One option, as Commander declares it.
#[derive(Debug, Clone, Copy)]
pub struct OptionSpec {
    pub short: Option<char>,
    pub long: &'static str,
    pub arity: Arity,
    /// Commander's rendering, used in `option '…' argument missing`.
    pub display: &'static str,
}

/// One subcommand.
#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// Maximum positional operands, or `None` when variadic.
    pub max_operands: Option<usize>,
    pub options: &'static [OptionSpec],
    /// Help text. For a command the reference CLI has, it is byte-identical to the reference's
    /// but for the deliberate deviations: `--plain` and the short form it took from `--pr`, and
    /// `install`'s multi-source surface. `list`, `config` and `logout` have no counterpart
    /// there, so theirs is ours alone.
    pub help: &'static str,
}

impl CommandSpec {
    /// Whether `token` names this command.
    #[must_use]
    pub fn matches(&self, token: &str) -> bool {
        self.name == token || self.aliases.contains(&token)
    }

    /// The option `token` names, whether it belongs to this command or to the root.
    ///
    /// Root options are global, so `vendor sync -c path` is legal; without the fallback the
    /// scanner would not know `-c` consumes `path` and would count it as an operand.
    fn option_for(&self, token: &str) -> Option<&OptionSpec> {
        self.options.iter().chain(ROOT_OPTIONS).find(|option| {
            option.long == token
                || option
                    .short
                    .is_some_and(|short| token.len() == 2 && token.ends_with(short))
        })
    }

    /// Counts positional operands in a sub-argv, the way Commander separates them from options.
    #[must_use]
    pub fn count_operands(&self, args: &[String]) -> usize {
        let mut operands = 0;
        let mut index = 0;
        while index < args.len() {
            let token = &args[index];
            if token == "--" {
                return operands + (args.len() - index - 1);
            }
            if !is_option_like(token) {
                operands += 1;
                index += 1;
                continue;
            }
            let arity = self
                .option_for(token.split('=').next().unwrap_or(token))
                .map_or(Arity::None, |option| option.arity);
            index += 1;
            if token.contains('=') {
                continue;
            }
            match arity {
                Arity::None => {}
                Arity::Optional => {
                    if args.get(index).is_some_and(|next| !is_option_like(next)) {
                        index += 1;
                    }
                }
                Arity::Many => {
                    while args.get(index).is_some_and(|next| !is_option_like(next)) {
                        index += 1;
                    }
                }
            }
        }
        operands
    }
}

/// Whether a token would be read as an option rather than a value.
#[must_use]
pub fn is_option_like(token: &str) -> bool {
    token.len() > 1 && token.starts_with('-')
}

const CONFIG_OPTION: OptionSpec = OptionSpec {
    short: Some('c'),
    long: "--config",
    // Its value is required, so it always consumes the next token; `Optional` is what the
    // scanner needs - it consumes one when present, and a missing one is clap's to reject.
    arity: Arity::Optional,
    display: "-c, --config <file/folder path>",
};

const PLAIN_OPTION: OptionSpec = OptionSpec {
    short: Some('p'),
    long: "--plain",
    arity: Arity::None,
    display: "-p, --plain",
};

/// The root command's own options.
///
/// `--plain` is global, so it may also appear after the subcommand; being `Arity::None` it needs
/// no special handling when operands are counted.
pub const ROOT_OPTIONS: &[OptionSpec] = &[CONFIG_OPTION, PLAIN_OPTION];

/// Help text for `vendor` with no subcommand.
pub const ROOT_HELP: &str = include_str!("help/root.txt");

/// Every subcommand, in the order the root help lists them.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "init",
        aliases: &[],
        max_operands: Some(1),
        options: &[
            OptionSpec {
                short: None,
                long: "--folder",
                // Its value is required; `Optional` is how the scanner consumes it, as for `-c`.
                arity: Arity::Optional,
                display: "--folder <path>",
            },
            OptionSpec {
                short: Some('y'),
                long: "--yes",
                arity: Arity::None,
                display: "-y, --yes",
            },
        ],
        help: include_str!("help/init.txt"),
    },
    CommandSpec {
        name: "sync",
        aliases: &["s"],
        max_operands: Some(0),
        options: &[
            OptionSpec {
                short: Some('f'),
                long: "--force",
                arity: Arity::None,
                display: "-f, --force",
            },
            OptionSpec {
                short: None,
                long: "--dry-run",
                arity: Arity::None,
                display: "--dry-run",
            },
            OptionSpec {
                short: None,
                long: "--offline",
                arity: Arity::None,
                display: "--offline",
            },
            OptionSpec {
                short: None,
                long: "--trust",
                arity: Arity::None,
                display: "--trust",
            },
        ],
        help: include_str!("help/sync.txt"),
    },
    CommandSpec {
        name: "update",
        aliases: &["upgrade", "bump", "up", "u"],
        max_operands: None,
        options: &[
            OptionSpec {
                // No short: `-p` means `--plain` everywhere.
                short: None,
                long: "--pr",
                arity: Arity::None,
                display: "--pr",
            },
            OptionSpec {
                short: None,
                long: "--no-install",
                arity: Arity::None,
                display: "--no-install",
            },
            OptionSpec {
                short: None,
                long: "--json",
                arity: Arity::None,
                display: "--json",
            },
            OptionSpec {
                short: None,
                long: "--dry-run",
                arity: Arity::None,
                display: "--dry-run",
            },
            OptionSpec {
                short: None,
                long: "--offline",
                arity: Arity::None,
                display: "--offline",
            },
            OptionSpec {
                short: None,
                long: "--trust",
                arity: Arity::None,
                display: "--trust",
            },
        ],
        help: include_str!("help/update.txt"),
    },
    CommandSpec {
        name: "outdated",
        aliases: &["o"],
        max_operands: Some(0),
        options: &[OptionSpec {
            short: None,
            long: "--json",
            arity: Arity::None,
            display: "--json",
        }],
        help: include_str!("help/outdated.txt"),
    },
    CommandSpec {
        name: "install",
        aliases: &["add", "i", "a"],
        // Every operand is a source, and there is no limit on how many can be installed at once.
        max_operands: None,
        options: &[
            OptionSpec {
                short: Some('n'),
                long: "--name",
                arity: Arity::Optional,
                display: "-n, --name [name]",
            },
            OptionSpec {
                short: Some('f'),
                long: "--files",
                arity: Arity::Many,
                display: "-f, --files <files...>",
            },
            OptionSpec {
                short: None,
                long: "--refresh",
                arity: Arity::None,
                display: "--refresh",
            },
            OptionSpec {
                short: None,
                long: "--dry-run",
                arity: Arity::None,
                display: "--dry-run",
            },
            OptionSpec {
                short: None,
                long: "--offline",
                arity: Arity::None,
                display: "--offline",
            },
            OptionSpec {
                short: None,
                long: "--list",
                arity: Arity::None,
                display: "--list",
            },
            OptionSpec {
                short: None,
                long: "--trust",
                arity: Arity::None,
                display: "--trust",
            },
        ],
        help: include_str!("help/install.txt"),
    },
    CommandSpec {
        name: "search",
        aliases: &["find"],
        max_operands: None,
        options: &[OptionSpec {
            short: None,
            long: "--refresh",
            arity: Arity::None,
            display: "--refresh",
        }],
        help: include_str!("help/search.txt"),
    },
    CommandSpec {
        name: "uninstall",
        aliases: &["remove", "delete", "del", "rm"],
        max_operands: None,
        options: &[
            OptionSpec {
                short: None,
                long: "--keep",
                arity: Arity::None,
                display: "--keep",
            },
            OptionSpec {
                short: None,
                long: "--dry-run",
                arity: Arity::None,
                display: "--dry-run",
            },
        ],
        help: include_str!("help/uninstall.txt"),
    },
    CommandSpec {
        name: "list",
        aliases: &["ls"],
        max_operands: Some(0),
        options: &[],
        help: include_str!("help/list.txt"),
    },
    CommandSpec {
        name: "config",
        aliases: &["cfg"],
        // `edit [editor]` is the longest form, so two operands is the most `config` ever takes.
        max_operands: Some(2),
        options: &[],
        help: include_str!("help/config.txt"),
    },
    CommandSpec {
        name: "login",
        aliases: &["auth"],
        max_operands: Some(1),
        options: &[],
        help: include_str!("help/login.txt"),
    },
    CommandSpec {
        name: "trust",
        aliases: &[],
        max_operands: Some(0),
        options: &[OptionSpec {
            short: None,
            long: "--dry-run",
            arity: Arity::None,
            display: "--dry-run",
        }],
        help: include_str!("help/trust.txt"),
    },
    CommandSpec {
        name: "logout",
        aliases: &[],
        max_operands: Some(0),
        options: &[],
        help: include_str!("help/logout.txt"),
    },
    CommandSpec {
        name: "completions",
        aliases: &[],
        max_operands: Some(1),
        options: &[],
        help: include_str!("help/completions.txt"),
    },
];

/// Looks a command up by name or alias.
#[must_use]
pub fn find(token: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|command| command.matches(token))
}

/// Looks an option up across the root and a command, for `argument missing` wording.
#[must_use]
pub fn option_display(command: Option<&CommandSpec>, id: &str) -> Option<&'static str> {
    let haystack = command.map_or(ROOT_OPTIONS, |c| c.options);
    haystack
        .iter()
        .chain(ROOT_OPTIONS)
        .find(|option| option.long.trim_start_matches('-') == id)
        .map(|option| option.display)
}

#[cfg(test)]
mod tests {
    use super::{find, is_option_like, option_display};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn aliases_resolve_to_their_command() {
        assert_eq!(find("s").unwrap().name, "sync");
        assert_eq!(find("bump").unwrap().name, "update");
        assert_eq!(find("rm").unwrap().name, "uninstall");
        assert_eq!(find("auth").unwrap().name, "login");
        assert_eq!(find("ls").unwrap().name, "list");
        assert_eq!(find("cfg").unwrap().name, "config");
        assert_eq!(find("find").unwrap().name, "search");
        assert!(find("nope").is_none());
    }

    #[test]
    fn operand_counting_skips_options_and_their_values() {
        let install = find("install").unwrap();
        assert_eq!(install.count_operands(&args(&["React", "v1"])), 2);
        // A variadic option swallows every following value, so `v1` never becomes an operand.
        assert_eq!(
            install.count_operands(&args(&["React", "-f", "a.txt", "b.txt", "v1"])),
            1
        );
        assert_eq!(
            install.count_operands(&args(&["React", "v1", "-f", "a.txt"])),
            2
        );
        assert_eq!(install.count_operands(&args(&["-n", "Name", "React"])), 1);
        assert_eq!(install.count_operands(&args(&["--name=Foo", "React"])), 1);

        let sync = find("sync").unwrap();
        // A root option is global, so its value is not an operand wherever it appears.
        assert_eq!(sync.count_operands(&args(&["-c", "some/path"])), 0);
        assert_eq!(sync.count_operands(&args(&["-c", "some/path", "extra"])), 1);
        assert_eq!(
            install.count_operands(&args(&["React", "v1", "--config", "p"])),
            2
        );
        assert_eq!(sync.count_operands(&args(&["-f"])), 0);
        assert_eq!(sync.count_operands(&args(&["-f", "extra"])), 1);
    }

    #[test]
    fn double_dash_makes_everything_an_operand() {
        let sync = find("sync").unwrap();
        assert_eq!(sync.count_operands(&args(&["--", "-f", "x"])), 2);
    }

    #[test]
    fn option_like_ignores_a_lone_dash() {
        assert!(is_option_like("-f"));
        assert!(is_option_like("--files"));
        assert!(!is_option_like("-"));
        assert!(!is_option_like("file"));
    }

    #[test]
    fn the_root_help_lists_every_command_in_table_order() {
        let mut searched_from = 0;
        for command in super::COMMANDS {
            // The name at the start of a help line, so `config` is not matched by `-c, --config`.
            let needle = format!(
                "
  {}",
                command.name
            );
            let found = super::ROOT_HELP[searched_from..]
                .find(&needle)
                .unwrap_or_else(|| panic!("`{}` is missing from the root help", command.name));
            searched_from += found + needle.len();
        }
    }

    /// The arity the scanner should use for a clap argument.
    fn arity(arg: &clap::Arg) -> super::Arity {
        if !arg.get_action().takes_values() {
            super::Arity::None
        } else if arg
            .get_num_args()
            .is_some_and(|range| range.max_values() > 1)
        {
            super::Arity::Many
        } else {
            super::Arity::Optional
        }
    }

    /// Asserts that every long option clap knows is in `options` with the same arity, and in
    /// `help`.
    fn check(command: &str, args: &[&clap::Arg], options: &[super::OptionSpec], help: &str) {
        for arg in args {
            let Some(long) = arg.get_long() else {
                continue;
            };
            let long = format!("--{long}");
            let option = options
                .iter()
                .find(|option| option.long == long)
                .unwrap_or_else(|| panic!("`{command} {long}` is missing from spec.rs"));
            assert_eq!(option.arity, arity(arg), "`{command} {long}` arity");
            assert!(
                help.contains(&long),
                "`{command} {long}` is missing from the help"
            );
        }
    }

    #[test]
    fn the_spec_and_the_help_agree_with_clap() {
        use clap::CommandFactory;
        let cli = crate::cli::Cli::command();
        let root: Vec<&clap::Arg> = cli.get_arguments().collect();
        check("vendor", &root, super::ROOT_OPTIONS, super::ROOT_HELP);
        for command in cli.get_subcommands() {
            let name = command.get_name();
            let spec = find(name).unwrap_or_else(|| panic!("`{name}` is missing from spec.rs"));
            let args: Vec<&clap::Arg> = command
                .get_arguments()
                .filter(|arg| !arg.is_global_set())
                .collect();
            check(name, &args, spec.options, spec.help);
        }
    }

    #[test]
    fn option_display_uses_commander_wording() {
        assert_eq!(
            option_display(find("install"), "files"),
            Some("-f, --files <files...>")
        );
        // `<…>`, not the reference's `[…]`: the value is required here.
        assert_eq!(
            option_display(None, "config"),
            Some("-c, --config <file/folder path>")
        );
    }
}
