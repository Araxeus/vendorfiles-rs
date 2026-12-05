//! End-to-end tests for the `vendor` binary.
//!
//! Everything here runs offline. The help fixtures were captured from the reference
//! `vendorfiles@1.4.2` CLI, so a diff against them is a real parity regression, not a
//! self-consistency check.

use std::path::Path;
use std::process::{Command, Output};

/// The built binary in `dir`, in an environment that can't redirect config discovery, grant
/// credentials, or turn colours off.
fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vendor"));
    command
        .args(args)
        .current_dir(dir)
        .env_remove("VENDOR_CONFIG")
        .env_remove("DEFAULT_VENDOR_CONFIG")
        .env_remove("INIT_CWD")
        .env_remove("PWD")
        .env_remove("NO_COLOR")
        .env("GITHUB_TOKEN", "")
        .env("VENDOR_NO_KEYRING", "1")
        .env("VENDOR_STATE_DIR", state_dir());
    command
}

/// The local state folder every run in this process shares, away from the real one.
fn state_dir() -> &'static Path {
    static STATE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    STATE
        .get_or_init(|| tempfile::tempdir().expect("temp dir"))
        .path()
}

/// Runs the built binary in `dir` and returns its output.
fn vendor(dir: &Path, args: &[&str]) -> Output {
    command(dir, args)
        .output()
        .expect("running the vendor binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n")
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

/// A temporary project directory containing `vendor.json`.
fn project(config: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("vendor.json"), config).expect("writing config");
    dir
}

/// The config path in `dir` as the binary resolves it, with the trailing newline it prints.
///
/// The search canonicalises the folder it starts from before joining a config name onto it, and
/// a temporary directory is rarely its own canonical self: on macOS `/var` is a symlink to
/// `/private/var`, and on Windows `TEMP` can be an 8.3 short name (`RUNNER~1`). Comparing against
/// the raw `tempdir()` path passes on Linux and fails on both of the others while the binary is
/// right, so the same resolution is done here.
fn resolved_config(dir: &Path) -> String {
    let folder = std::fs::canonicalize(dir).expect("canonicalising the project folder");
    let text = folder.to_string_lossy().into_owned();
    // `canonicalize` hands back a `\\?\` path on Windows, which `fsx::simplify` strips off a
    // plain drive path before anything is printed.
    let simplified = text
        .strip_prefix(r"\\?\")
        .filter(|rest| {
            let mut chars = rest.chars();
            matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
                && chars.next() == Some(':')
                && chars.next() == Some('\\')
        })
        .unwrap_or(&text);
    format!("{}\n", Path::new(simplified).join("vendor.json").display())
}

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/help")
        .join(format!("{name}.txt"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

/// Width of the root help's first column, wide enough for `update`'s alias list.
const ROOT_HELP_COLUMN: usize = 55;

/// Re-aligns every two-column help line so its description starts at `column`.
///
/// A row's name and description are separated by the first run of two or more spaces after the
/// indent.
fn repad_columns(text: &str, column: usize) -> String {
    text.lines()
        .map(|line| {
            let Some(body) = line.strip_prefix("  ") else {
                return line.to_owned();
            };
            match body.split_once("  ") {
                Some((name, description)) => {
                    format!(
                        "{:<column$}{}",
                        format!("  {name}"),
                        description.trim_start()
                    )
                }
                None => line.to_owned(),
            }
        })
        .map(|line| line + "\n")
        .collect()
}

/// The reference help, plus every place our help deliberately differs from it.
///
/// The fixtures stay exactly as captured from `vendorfiles@1.4.2`, so both facts stay checkable:
/// what the reference printed, and how we depart from it. Three decisions account for the deltas,
/// all recorded in `docs/DESIGN.md` §6 - `-p` means `--plain` everywhere, so `--pr` gave up its
/// short form; `install` takes any number of sources, with the version moved out of its second
/// operand into `source@version`; and `list`, `config` and `logout` are commands the reference
/// never had, so the root help gains lines with nothing to compare against. Usage lines also
/// list every alias, which widens the root help's first column. `sync`, `update` and `install`
/// take `--trust`, which the reference never had either, and `sync` takes names like `update`.
fn expected_help(name: &str) -> String {
    let reference = fixture(name);
    match name {
        "root" => expected_root_help(&reference),
        "sync" => expected_sync_help(&reference),
        "update" => reference
            .replace(
                "  -p|--pr     Output pull request text for gh action (default: false)
  -h, --help  display help for command",
                &format!(
                    "{:<23}Output pull request text for gh action (default: false)
{:<23}Write the new versions to the config, download nothing
{:<23}Print the version changes as JSON
{:<23}{DRY_RUN} updating does, change nothing
{:<23}With --dry-run, skip the network
{:<23}{TRUST}
{:<23}display help for command",
                    "  --pr",
                    "  --no-install",
                    "  --json",
                    "  --dry-run",
                    "  --offline",
                    "  --trust",
                    "  -h, --help"
                ),
            )
            .replace(
                "    vendor update React Express
",
                "    vendor update React Express
    vendor update --dry-run
    vendor update --no-install
    vendor update --json
    vendor update --pr
",
            )
            .replace(
                "release)\n\nOptions:\n",
                "release)\n\nArguments:\n  names                Dependencies to update (default: all)\n\nOptions:\n",
            )
            .replace(
                "Usage: vendor update|upgrade ",
                "Usage: vendor update|upgrade|bump|up|u ",
            ),
        // Names are required, so the help no longer offers to uninstall everything.
        "uninstall" => reference
            .replace(
                "Usage: vendor uninstall|remove [options] [names...]",
                "Usage: vendor uninstall|remove|delete|del|rm [options] <names...>",
            )
            .replace(
                "Uninstall all/selected dependencies",
                "Uninstall the named dependencies",
            )
            .replace(
                "Options:\n",
                "Options:\n  --keep      Remove config and lock entries, keeping files and programs\n  --dry-run   Print what uninstalling does, change nothing\n",
            )
            .replace(
                "    vendor remove React youtube-music\n",
                "    vendor remove React youtube-music\n    vendor rm qbittorrent --keep\n    vendor rm ripgrep --dry-run\n",
            ),
        "install" => expected_install_help(&reference),
        "outdated" => reference
            .replace(
                "Options:
",
                "Options:
  --json      Print the newer versions as JSON
",
            )
            .replace("    vendor o
", "    vendor o
    vendor outdated --json
"),
        _ => reference,
    }
}

/// What `--trust` says in every help screen that lists it.
const TRUST: &str = "Trust this config for this run: run installers, write outside its folder";
const DRY_RUN: &str = "Print what";

/// The sync help's deltas from the reference.
fn expected_sync_help(reference: &str) -> String {
    reference
        .replace(
            "  -f, --force  Force sync\n  -h, --help   display help for command",
            &format!(
                "{:<23}Force sync\n{:<23}{DRY_RUN} syncing does, change nothing\n{:<23}With --dry-run, skip the network\n{:<23}{TRUST}\n{:<23}display help for command",
                "  -f, --force", "  --dry-run", "  --offline", "  --trust", "  -h, --help"
            ),
        )
        .replace(
            "    vendor sync -f\n",
            "    vendor sync -f\n    vendor sync React Express --force\n    vendor sync --dry-run\n",
        )
        .replace(
            "config file\n\nOptions:\n",
            "config file\n\nArguments:\n  names                Dependencies to sync (default: all)\n\nOptions:\n",
        )
        .replace("Usage: vendor sync|s [options]", "Usage: vendor sync|s [options] [names...]")
        .replace("Sync all dependencies", "Sync all/selected dependencies")
}

/// The root help's deltas from the reference.
///
/// The config value is required here, so it is `<…>` rather than the reference's `[…]`.
fn expected_root_help(reference: &str) -> String {
    repad_columns(
        &reference
        .replace("  sync|s [options]  ", "  sync|s [options] [names...]  ")
        .replace(
            "  -c, --config [file/folder path]",
            "  -c, --config <file/folder path>",
        )
        .replace(
            "  install|add [options] <url/name> [version]  Install a dependency",
            &format!(
                "{:<46}{}
{:<46}{}",
                "  install|add [options] <url/name...>",
                "Install dependencies",
                "  search|find [options] [terms...]",
                "Find programs to install by name"
            ),
        )
        .replace(
            "  help [command]                              display help for command",
            "  trust [options]                             Remember approvals for this config\n  logout                                      Log out of GitHub\n  completions <shell>                         Print a shell completion script\n  help [command]                              display help for command",
        )
        // `list` and `config` have no counterpart in the reference at all - nor does
        // `logout`, inserted alongside `completions` above.
        .replace(
            "  login|auth [token]",
            &format!(
                "{}\n{}\n  login|auth [token]",
                format_args!(
                    "{:<46}{}",
                    "  list|ls", "List dependencies in the config file"
                ),
                format_args!(
                    "{:<46}{}",
                    "  config|cfg [command]", "Show or edit the config file"
                )
            ),
        )
        .replace(
            "  -v, --version",
            &format!(
                "{}\n  -v, --version",
                format_args!(
                    "{:<46}{}",
                    "  -p, --plain", "Print plain lines, with no live display or prompts"
                )
            ),
        )
        // `init` is ours alone too.
        .replace(
            "Commands:
",
            &format!(
                "Commands:
{:<46}Create a config file
",
                "  init [options] [format/path]"
            ),
        )
        .replace("  update|upgrade ", "  update|upgrade|bump|up|u ")
        .replace("  install|add ", "  install|add|i|a ")
        .replace(
            "  uninstall|remove [names...]",
            "  uninstall|remove|delete|del|rm [options] <names...>",
        )
        .replace("  outdated|o ", "  outdated|o [options] ")
        .replace(
            "Login to GitHub\n",
            "Login to GitHub, or check it with auth status\n",
        ),
        ROOT_HELP_COLUMN,
    )
}

/// The install help's deltas from the reference.
///
/// `--refresh` is ours, and the summary mentions the registry the reference has no idea
/// about. `install` also takes any number of sources now, each carrying its own version
/// as `source@version`, so the usage line, the summary, the argument list and one example
/// all depart from the reference.
fn expected_install_help(reference: &str) -> String {
    reference
        .replace(
            "Usage: vendor install|add [options] <url/name> [version]",
            "Usage: vendor install|add|i|a [options] <url/name...>",
        )
        .replace(
            "Install a dependency. origin can be a GitHub repo URL or owner/repo format or
name of repo to search for.",
            "Install dependencies. Each source can be a GitHub repo URL or owner/repo format
or name of repo to search for, and may pin a version as source@version.",
        )
        .replace(
            "  url/name                GitHub repo URL or owner/repo format or name of repo
                          to search for
  version                 Version to install",
            "  url/name                GitHub repo URL or owner/repo format or name of repo
                          to search for, optionally as source@version",
        )
        .replace(
            "  -h, --help              display help for command",
            &format!(
                "{:<26}{}
{:<26}{}
{:<26}{}
{:<26}{}
{:<26}{}
  -h, --help              display help for command",
                "  --refresh",
                "Re-check the program registry",
                "  --dry-run",
                "Print the entry and what installing does, change nothing",
                "  --offline",
                "With --dry-run, skip the network",
                "  --list",
                "List programs installable by name",
                "  --trust",
                TRUST
            ),
        )
        .replace(
            "Files have to be provided with -f or --files <files...>",
            "A name in the program registry needs no files; otherwise provide them with -f or
--files <files...>. vendor search lists the names it knows.",
        )
        .replace(
            "    vendor add Araxeus/vendorfiles v1.0.0 -f README.md LICENSE",
            "    vendor add Araxeus/vendorfiles@v1.0.0 -f README.md LICENSE
    vendor add rg fd
    vendor add --list",
        )
}

// ---------------------------------------------------------------------------------------
// Help and version
// ---------------------------------------------------------------------------------------

#[test]
fn help_matches_the_reference_byte_for_byte() {
    let dir = project("{}");
    for (name, args) in [
        ("root", vec!["--help"]),
        ("root", vec!["-h"]),
        ("root", vec!["help"]),
        ("sync", vec!["sync", "--help"]),
        ("sync", vec!["help", "sync"]),
        ("sync", vec!["s", "-h"]),
        ("update", vec!["update", "--help"]),
        ("update", vec!["bump", "-h"]),
        ("outdated", vec!["outdated", "--help"]),
        ("install", vec!["install", "--help"]),
        ("install", vec!["i", "-h"]),
        ("uninstall", vec!["uninstall", "--help"]),
        ("uninstall", vec!["rm", "-h"]),
        ("login", vec!["login", "--help"]),
        ("login", vec!["auth", "-h"]),
    ] {
        let out = vendor(dir.path(), &args);
        assert_eq!(
            stdout(&out),
            expected_help(name),
            "stdout for `vendor {args:?}`"
        );
        assert_eq!(stderr(&out), "", "stderr for `vendor {args:?}`");
        assert_eq!(code(&out), 0, "exit code for `vendor {args:?}`");
    }
}

#[test]
fn version_is_printed_alone() {
    let dir = project("{}");
    for args in [vec!["-v"], vec!["--version"]] {
        let out = vendor(dir.path(), &args);
        assert_eq!(stdout(&out), format!("{}\n", env!("CARGO_PKG_VERSION")));
        assert_eq!(code(&out), 0);
    }
}

#[test]
fn help_is_answered_before_missing_arguments_are_reported() {
    let dir = project("{}");
    // `install` needs <url/name>, but `-h` still wins.
    let out = vendor(dir.path(), &["install", "-h"]);
    assert_eq!(stdout(&out), expected_help("install"));
    assert_eq!(code(&out), 0);
}

// ---------------------------------------------------------------------------------------
// Shell completions
// ---------------------------------------------------------------------------------------

#[test]
fn every_supported_shell_gets_a_script() {
    // No config anywhere: a completion script has nothing to do with a project.
    let dir = tempfile::tempdir().expect("temp dir");
    for shell in ["bash", "elvish", "fish", "powershell", "zsh"] {
        let out = vendor_with_registry(dir.path(), &["completions", shell]);
        assert_eq!(code(&out), 0, "exit code for {shell}: {}", stderr(&out));
        assert_eq!(stderr(&out), "", "stderr for {shell}");
        let script = stdout(&out);
        assert!(script.len() > 200, "{shell} script looks empty: {script}");
        assert!(
            script.contains("vendor"),
            "{shell} script does not mention the binary"
        );
    }
}

#[test]
fn the_script_covers_the_flags_it_was_generated_from() {
    // Generated from the parser, so our own additions appear without being listed twice.
    let dir = tempfile::tempdir().expect("temp dir");
    let script = stdout(&vendor_with_registry(dir.path(), &["completions", "bash"]));
    for expected in [
        "--plain",
        "--refresh",
        "--config",
        "uninstall",
        "completions",
    ] {
        assert!(
            script.contains(expected),
            "{expected} missing from the script"
        );
    }
}

#[test]
fn the_script_covers_the_help_and_version_surface() {
    // `Cli` disables clap's help and version handling because `help::intercept` answers them, so
    // a script generated from the parser alone would promise less than the binary accepts.
    let dir = tempfile::tempdir().expect("temp dir");
    let script = stdout(&vendor_with_registry(dir.path(), &["completions", "bash"]));
    for expected in [
        // Root flags, offered before any command.
        r#"opts="-c -p -h -v --config --plain --help --version"#,
        // `help` is a command, and the arm that recognises it offers the topics.
        "vendor,help)",
        r#"opts="-c -p --config --plain init sync update outdated install search uninstall list config login trust logout completions"#,
        // Each real subcommand takes `-h` too; `help` itself must not, `vendor help -h` fails.
        r#"opts="-f -h -c -p --force --dry-run --offline --trust --help --config --plain"#,
    ] {
        assert!(
            script.contains(expected),
            "missing from the script: {expected}\n{script}"
        );
    }
}

#[test]
fn bash_and_zsh_offer_registry_names_to_install() {
    // fish, PowerShell and elvish scripts from clap_complete do not complete operands at all.
    let dir = tempfile::tempdir().expect("temp dir");
    for shell in ["bash", "zsh"] {
        let script = stdout(&vendor_with_registry(dir.path(), &["completions", shell]));
        let words: Vec<&str> = script
            .split(|c: char| !(c.is_alphanumeric() || c == '-'))
            .collect();
        for name in ["fd", "fdfind", "ripgrep", "rg", "plan9-tool"] {
            assert!(words.contains(&name), "{shell} does not offer {name}");
        }
    }
}

#[test]
fn an_unknown_shell_names_the_ones_that_work() {
    let dir = tempfile::tempdir().expect("temp dir");
    let out = vendor_with_registry(dir.path(), &["completions", "tcsh"]);
    assert_eq!(code(&out), 1);
    let message = stderr(&out);
    assert!(message.contains("tcsh"), "{message}");
    for shell in ["bash", "elvish", "fish", "powershell", "zsh"] {
        assert!(message.contains(shell), "{shell} not offered: {message}");
    }
}

#[test]
fn the_shell_name_is_case_insensitive() {
    let dir = tempfile::tempdir().expect("temp dir");
    assert_eq!(
        code(&vendor_with_registry(dir.path(), &["completions", "Bash"])),
        0
    );
    assert_eq!(
        code(&vendor_with_registry(
            dir.path(),
            &["completions", "PowerShell"]
        )),
        0
    );
}

#[test]
fn our_own_commands_serve_the_help_we_ship() {
    let dir = project("{}");
    // No reference fixture to diff against - the reference has no such command - so this checks
    // the binary serves the text we ship, through both routes.
    for command in ["completions", "logout", "search"] {
        let served = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("src/help/{command}.txt")),
        )
        .expect("the served help text")
        .replace("\r\n", "\n");
        for args in [vec![command, "--help"], vec!["help", command]] {
            let out = vendor(dir.path(), &args);
            assert_eq!(stdout(&out), served, "stdout for `vendor {args:?}`");
            assert_eq!(code(&out), 0);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Argument errors - Commander's wording, and always exit 1
// ---------------------------------------------------------------------------------------

#[test]
fn argument_errors_match_the_reference() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    for (args, expected) in [
        (vec!["frobnicate"], "error: unknown command 'frobnicate'\n"),
        (vec!["sync", "--nope"], "error: unknown option '--nope'\n"),
        (
            vec!["uninstall", "--bad"],
            "error: unknown option '--bad'\n",
        ),
        (
            vec!["install"],
            "error: missing required argument 'url/name'\n",
        ),
        (
            vec!["install", "-n"],
            "error: missing required argument 'url/name'\n",
        ),
        (
            vec!["install", "--files"],
            "error: option '-f, --files <files...>' argument missing\n",
        ),
        (
            vec!["sync", "-c"],
            "error: option '-c, --config <file/folder path>' argument missing\n",
        ),
        (
            vec!["uninstall", "-c"],
            "error: option '-c, --config <file/folder path>' argument missing\n",
        ),
        (
            vec!["outdated", "extra"],
            "error: too many arguments for 'outdated'. Expected 0 arguments but got 1.\n",
        ),
    ] {
        let out = vendor(dir.path(), &args);
        assert_eq!(stderr(&out), expected, "stderr for `vendor {args:?}`");
        assert_eq!(stdout(&out), "", "stdout for `vendor {args:?}`");
        assert_eq!(code(&out), 1, "exit code for `vendor {args:?}`");
    }
}

#[test]
fn no_command_prints_usage_to_stderr_and_fails() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    for args in [vec![], vec!["--config"], vec!["help", "nope"]] {
        let out = vendor(dir.path(), &args);
        assert_eq!(
            stderr(&out),
            expected_help("root"),
            "stderr for `vendor {args:?}`"
        );
        assert_eq!(stdout(&out), "", "stdout for `vendor {args:?}`");
        assert_eq!(code(&out), 1, "exit code for `vendor {args:?}`");
    }
}

// ---------------------------------------------------------------------------------------
// Config discovery and validation
// ---------------------------------------------------------------------------------------

#[test]
fn no_color_turns_the_colours_off() {
    let dir = tempfile::tempdir().unwrap();
    let out = command(dir.path(), &["sync"])
        .env("NO_COLOR", "1")
        .output()
        .expect("running the vendor binary");
    assert_eq!(
        stderr(&out),
        "ERROR: No configuration file found in the current directory. Run vendor init to create one.\n"
    );
}

#[test]
fn a_missing_config_is_reported_in_colour_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let out = vendor(dir.path(), &["sync"]);
    assert_eq!(
        stderr(&out),
        "\u{1b}[31mERROR: No configuration file found in the current directory. Run vendor init to create one.\u{1b}[0m\n"
    );
    assert_eq!(code(&out), 1);
}

/// A temporary folder holding only `package.json`.
fn npm_project(package_json: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("package.json"), package_json).expect("writing package.json");
    dir
}

#[test]
fn a_package_json_without_vendor_keys_is_not_a_config() {
    let dir = npm_project(r#"{"name": "app"}"#);
    let out = vendor(dir.path(), &["sync"]);
    assert!(
        stderr(&out).contains("No configuration file found"),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&out), 1);
}

#[test]
fn a_bare_package_json_is_named_in_the_missing_config_error() {
    let dir = npm_project(r#"{"name": "app"}"#);
    let out = vendor(dir.path(), &["add", "a/b", "-f", "x"]);
    assert!(
        stderr(&out).contains("or vendor init package.json to use package.json."),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&out), 1);
    // Nobody is at the terminal to agree, so nothing is created.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn install_warns_when_a_bare_package_json_sends_it_to_the_default_config() {
    let fallback = project(r#"{"vendorDependencies":{}}"#);
    let dir = npm_project(r#"{"name": "app"}"#);
    // Fails before downloading anything, after the warning.
    let out = vendor_with_default_config(dir.path(), fallback.path(), &["add", "a/b"]);
    assert!(
        stderr(&out).contains("WARNING: package.json has no vendor keys, so this installs into"),
        "{}",
        stderr(&out)
    );

    // A config of the folder's own wins over package.json, so there is nothing to warn about.
    std::fs::write(
        dir.path().join("vendor.json"),
        r#"{"vendorDependencies":{}}"#,
    )
    .unwrap();
    let out = vendor_with_default_config(dir.path(), fallback.path(), &["add", "a/b"]);
    assert!(!stderr(&out).contains("WARNING"), "{}", stderr(&out));
}

#[test]
fn a_package_json_with_any_vendor_key_is_a_config() {
    for key in ["vendorConfig", "vendorDependencies", "defaultVendorOptions"] {
        let dir = npm_project(&format!(r#"{{"name": "app", "{key}": {{}}}}"#));
        let out = vendor(dir.path(), &["sync"]);
        assert_eq!(stderr(&out), "", "{key}");
        assert_eq!(code(&out), 0, "{key}");
    }
}

#[test]
fn a_package_json_named_by_the_config_option_is_used_without_vendor_keys() {
    let dir = npm_project(r#"{"name": "app"}"#);
    let file = dir.path().join("package.json").display().to_string();
    let out = vendor(dir.path(), &["sync", "-c", &file]);
    assert_eq!(stderr(&out), "");
    assert_eq!(code(&out), 0);
}

/// Runs `vendor init` in `dir`, where nobody is at the terminal to answer questions.
fn init(dir: &Path, args: &[&str]) -> Output {
    vendor(dir, &[&["init"], args].concat())
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn init_writes_a_yaml_config_that_sync_accepts() {
    let dir = tempfile::tempdir().unwrap();
    let out = init(dir.path(), &[]);
    assert!(
        stdout(&out).contains("SUCCESS: Created"),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&out), 0);
    let text = read(&dir.path().join("vendor.yml"));
    assert!(
        text.contains(
            "vendorFolder: ./vendor
"
        ),
        "{text}"
    );

    let out = vendor(dir.path(), &["sync"]);
    assert_eq!(stderr(&out), "");
    assert_eq!(code(&out), 0);
}

#[test]
fn init_takes_a_format_a_file_or_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (args, created) in [
        (vec!["json5"], root.join("vendor.json5")),
        (vec!["tools/vendor.json"], root.join("tools/vendor.json")),
        (vec!["deps"], root.join("deps/vendor.yml")),
        (vec!["-c", "other"], root.join("other/vendor.yml")),
    ] {
        let out = init(root, &args);
        assert_eq!(code(&out), 0, "{args:?}: {}", stderr(&out));
        assert!(created.is_file(), "{args:?}");
    }
}

#[test]
fn init_picks_toml_for_rust_and_python_projects() {
    for marker in ["Cargo.toml", "pyproject.toml"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(marker), "").unwrap();
        assert_eq!(code(&init(dir.path(), &[])), 0);
        assert!(dir.path().join("vendor.toml").is_file(), "{marker}");
    }
}

#[test]
fn init_keeps_out_of_a_vendor_folder_another_tool_owns() {
    for marker in ["go.mod", "composer.json", "Gemfile"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(marker), "").unwrap();
        assert_eq!(code(&init(dir.path(), &[])), 0);
        let text = read(&dir.path().join("vendor.yml"));
        assert!(
            text.contains(
                "vendorFolder: ./vendorfiles
"
            ),
            "{marker}: {text}"
        );
    }
}

#[test]
fn init_writes_the_folder_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(code(&init(dir.path(), &["--folder", "./bin"])), 0);
    assert!(read(&dir.path().join("vendor.yml")).contains(
        "vendorFolder: ./bin
"
    ));
}

#[test]
fn init_adds_vendor_keys_to_package_json() {
    let dir = npm_project(
        "{
  \"name\": \"app\"
}
",
    );
    let out = init(dir.path(), &["package.json"]);
    assert!(
        stdout(&out).contains("SUCCESS: Added vendor keys to"),
        "{}",
        stderr(&out)
    );
    let text = read(&dir.path().join("package.json"));
    assert!(
        text.starts_with(
            "{
  \"name\": \"app\",
  \"vendorConfig\""
        ),
        "{text}"
    );

    let out = vendor(dir.path(), &["sync"]);
    assert_eq!(stderr(&out), "");
    assert_eq!(code(&out), 0);
}

#[test]
fn init_refuses_what_it_cannot_create() {
    let existing = project(r#"{"vendorDependencies":{}}"#);
    let empty = tempfile::tempdir().unwrap();
    for (dir, args, message) in [
        (existing.path(), vec!["toml"], "a config already exists at"),
        (
            empty.path(),
            vec!["package.json"],
            "there is no package.json in",
        ),
        (empty.path(), vec!["deps.toml"], "is not a config file name"),
        (
            empty.path(),
            vec!["toml", "-c", "x"],
            "name the config once, either as an argument or with -c",
        ),
    ] {
        let out = init(dir, &args);
        assert!(stderr(&out).contains(message), "{args:?}: {}", stderr(&out));
        assert_eq!(code(&out), 1, "{args:?}");
    }
    assert_eq!(std::fs::read_dir(empty.path()).unwrap().count(), 0);
}

#[test]
fn sync_dry_run_lists_what_it_would_fetch_and_writes_nothing() {
    let dir = project(
        r#"{"vendorDependencies":{"tool":{"repository":"https://github.com/a/b","version":"v2","files":["LICENSE",{"{release}/tool-{version}.zip":["tool"]}]}}}"#,
    );
    let out = vendor(dir.path(), &["sync", "--dry-run", "--offline"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let printed = stdout(&out);
    // Piped, so the name is not a link.
    assert!(printed.contains("tool v2\n"), "{printed}");
    assert!(!printed.contains("\u{1b}]8;;"), "{printed}");
    assert!(printed.contains("LICENSE"), "{printed}");
    assert!(printed.contains("tool-2.zip  → tool"), "{printed}");
    assert!(printed.contains("2 files"), "{printed}");
    assert!(
        printed.contains("nothing was downloaded or written"),
        "{printed}"
    );
    assert!(!printed.contains("INFO"), "{printed}");
    assert!(!dir.path().join("vendor").exists());
}

#[test]
fn update_dry_run_offline_says_it_did_not_look_for_newer_versions() {
    let dir = project(
        r#"{"vendorDependencies":{"tool":{"repository":"https://github.com/a/b","version":"v2","files":["LICENSE"]}}}"#,
    );
    for args in [
        vec!["update", "--dry-run", "--offline"],
        vec!["update", "tool", "--dry-run", "--offline"],
    ] {
        let out = vendor(dir.path(), &args);
        assert_eq!(code(&out), 0, "{args:?}: {}", stderr(&out));
        assert!(
            stdout(&out).contains("newer versions were not looked up"),
            "{args:?}: {}",
            stdout(&out)
        );
    }
}

#[test]
fn dry_run_flags_refuse_what_they_cannot_do() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    for (args, message) in [
        (
            vec!["sync", "--offline"],
            "--offline only works with --dry-run",
        ),
        (
            vec!["update", "--offline"],
            "--offline only works with --dry-run",
        ),
        (
            vec!["add", "rg", "--offline"],
            "--offline only works with --dry-run",
        ),
        (
            vec!["update", "--pr", "--dry-run"],
            "can't be combined with --dry-run",
        ),
        (
            vec!["add", "--list", "--dry-run"],
            "--list only searches the registry",
        ),
        (
            vec!["add", "--list", "-n", "x"],
            "--list only searches the registry",
        ),
        (
            vec!["add", "rg", "--dry-run", "--offline", "--refresh"],
            "--refresh re-checks the registry over the network, so it can't be combined with --offline",
        ),
    ] {
        let out = vendor(dir.path(), &args);
        assert!(stderr(&out).contains(message), "{args:?}: {}", stderr(&out));
        assert_eq!(code(&out), 1, "{args:?}");
    }
}

#[test]
fn login_does_not_need_a_config_file() {
    // A deliberate divergence: the reference loads the config for every command.
    let dir = tempfile::tempdir().unwrap();
    let out = vendor(dir.path(), &["login", "--help"]);
    assert_eq!(stdout(&out), fixture("login"));
    assert_eq!(code(&out), 0);
}

#[test]
fn login_without_a_token_or_a_terminal_fails_fast() {
    let dir = tempfile::tempdir().unwrap();
    let out = vendor(dir.path(), &["login"]);
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("Pass a token: vendor login <token>, or set GITHUB_TOKEN"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn the_config_option_accepts_a_folder_or_a_file() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let elsewhere = tempfile::tempdir().unwrap();
    let folder = dir.path().to_string_lossy().into_owned();
    let file = dir
        .path()
        .join("vendor.json")
        .to_string_lossy()
        .into_owned();

    for location in [folder, file] {
        // Global, so either side of the subcommand, long or short.
        for args in [
            vec!["-c", &location, "sync"],
            vec!["sync", "-c", &location],
            vec!["sync", "--config", &location],
            vec!["outdated", "-c", &location],
        ] {
            let out = vendor(elsewhere.path(), &args);
            assert_eq!(stderr(&out), "", "stderr for `vendor {args:?}`");
            assert_eq!(code(&out), 0, "exit code for `vendor {args:?}`");
        }
    }
}

#[test]
fn the_vendor_config_env_var_is_honoured() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let elsewhere = tempfile::tempdir().unwrap();
    let out = command(elsewhere.path(), &["sync"])
        .env("VENDOR_CONFIG", dir.path())
        .output()
        .expect("running the vendor binary");
    assert_eq!(stderr(&out), "");
    assert_eq!(code(&out), 0);
}

/// Runs the binary in `dir` with `DEFAULT_VENDOR_CONFIG` pointing at `fallback`.
fn vendor_with_default_config(dir: &Path, fallback: &Path, args: &[&str]) -> Output {
    command(dir, args)
        .env("DEFAULT_VENDOR_CONFIG", fallback)
        .output()
        .expect("running the vendor binary")
}

#[test]
fn the_default_vendor_config_env_var_is_used_when_no_config_is_found() {
    let fallback = project(r#"{"vendorDependencies":{}}"#);
    let elsewhere = tempfile::tempdir().unwrap();
    let out = vendor_with_default_config(elsewhere.path(), fallback.path(), &["sync"]);
    assert_eq!(stderr(&out), "");
    assert_eq!(code(&out), 0);
}

#[test]
fn the_default_vendor_config_env_var_accepts_a_config_file() {
    let fallback = project(r#"{"vendorDependencies":{}}"#);
    let elsewhere = tempfile::tempdir().unwrap();
    let file = fallback.path().join("vendor.json");
    let out = vendor_with_default_config(elsewhere.path(), &file, &["sync"]);
    assert_eq!(stderr(&out), "");
    assert_eq!(code(&out), 0);
}

#[test]
fn the_default_vendor_config_env_var_is_ignored_when_a_config_is_found() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    // Reaching for this one instead would fail loudly.
    let fallback = project(r#"{"vendorConfig": "nope"}"#);
    let out = vendor_with_default_config(dir.path(), fallback.path(), &["sync"]);
    assert_eq!(stderr(&out), "");
    assert_eq!(code(&out), 0);
}

#[test]
fn an_explicit_config_option_never_falls_back_to_the_default() {
    let fallback = project(r#"{"vendorDependencies":{}}"#);
    let empty = tempfile::tempdir().unwrap();
    let location = empty.path().display().to_string();
    let out = vendor_with_default_config(empty.path(), fallback.path(), &["sync", "-c", &location]);
    assert!(
        stderr(&out).contains("No configuration file found in the current directory."),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&out), 1);
}

#[test]
fn a_default_vendor_config_pointing_nowhere_is_reported() {
    let elsewhere = tempfile::tempdir().unwrap();
    let missing = elsewhere.path().join("no-such-folder");
    let out = vendor_with_default_config(elsewhere.path(), &missing, &["sync"]);
    assert!(
        stderr(&out).contains(&format!("Could not read {}", missing.display())),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&out), 1);
}

#[test]
fn a_default_vendor_config_folder_without_a_config_reports_the_usual_error() {
    let elsewhere = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    let out = vendor_with_default_config(elsewhere.path(), empty.path(), &["sync"]);
    assert!(
        stderr(&out).contains("No configuration file found in the current directory."),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&out), 1);
}

#[test]
fn invalid_config_keys_are_reported() {
    let cases = [
        (
            r#"{"vendorDependencies": {"Foo": {"files": ["a"]}}}"#,
            "config key 'vendorDependencies.Foo.repository' is not a valid github url",
        ),
        (
            r#"{"vendorDependencies": {"Foo": {"repository": "https://github.com/a/b"}}}"#,
            "config key 'vendorDependencies.Foo.files' is not a valid file path, mapping, or array",
        ),
        (
            r#"{"vendorDependencies": {"Foo": {"repository": "https://github.com/a/b", "files": ["a"], "releaseRegex": "("}}}"#,
            "config key 'vendorDependencies.Foo.releaseRegex' must be a valid regex string",
        ),
        (r#"{"vendorConfig": "nope"}"#, "Invalid vendorConfig key in"),
        (
            r#"{"vendorDependencies": 7}"#,
            "Invalid vendorDependencies key in",
        ),
        (
            r#"{"vendorDependencies": {"a": {"repository": "https://github.com/a/a", "files": ["x"], "alias": 7}}}"#,
            "config key 'vendorDependencies.a.alias' must be a name or a list of names",
        ),
        (
            r#"{"vendorDependencies": {"a": {"repository": "https://github.com/a/a", "files": ["x"], "alias": ["z", ""]}}}"#,
            "config key 'vendorDependencies.a.alias' must be a name or a list of names",
        ),
        (
            r#"{"default": {"alias": "x"}, "vendorDependencies": {}}"#,
            "config key 'default.alias' is not allowed",
        ),
        (
            r#"{"vendorDependencies": {"a": {"repository": "https://github.com/a/a", "files": ["x"], "alias": "a"}}}"#,
            "config key 'vendorDependencies.a.alias' repeats 'a', which already names 'a'",
        ),
        (
            r#"{"vendorDependencies": {"a": {"repository": "https://github.com/a/a", "files": ["x"], "alias": ["z", "z"]}}}"#,
            "config key 'vendorDependencies.a.alias' repeats 'z', which already names 'a'",
        ),
        (
            r#"{"vendorDependencies": {"a": {"repository": "https://github.com/a/a", "files": ["x"]}, "b": {"repository": "https://github.com/b/b", "files": ["x"], "alias": "a"}}}"#,
            "config key 'vendorDependencies.b.alias' repeats 'a', which already names 'a'",
        ),
        (
            r#"{"vendorDependencies": {"a": {"repository": "https://github.com/a/a", "files": ["x"], "alias": "z"}, "b": {"repository": "https://github.com/b/b", "files": ["x"], "alias": "z"}}}"#,
            "config key 'vendorDependencies.b.alias' repeats 'z', which already names 'a'",
        ),
        (
            r#"{"vendorDependencies": {"a": {"repository": "https://github.com/a/a", "files": ["x"], "alias": "b"}, "b": {"repository": "https://github.com/b/b", "files": ["x"]}}}"#,
            "config key 'vendorDependencies.a.alias' repeats 'b', which already names 'b'",
        ),
    ];

    for (config, expected) in cases {
        let dir = project(config);
        let out = vendor(dir.path(), &["sync"]);
        let message = stderr(&out);
        assert!(
            message.contains(expected),
            "expected {expected:?} in {message:?}"
        );
        assert_eq!(code(&out), 1);
    }
}

#[test]
fn an_empty_dependency_map_says_so_and_succeeds() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    for args in [vec!["sync"], vec!["update"], vec!["outdated"]] {
        let out = vendor(dir.path(), &args);
        let printed = stdout(&out);
        assert!(
            printed.contains("INFO: no dependencies in") && printed.contains("vendor.json"),
            "stdout for `vendor {args:?}`: {printed}"
        );
        assert_eq!(stderr(&out), "", "stderr for `vendor {args:?}`");
        assert_eq!(code(&out), 0, "exit code for `vendor {args:?}`");
    }
}

// ---------------------------------------------------------------------------------------
// `config` and `list`, which the reference has no counterpart for
// ---------------------------------------------------------------------------------------

/// A config with two fully described entries and one that has nothing but files - the shapes
/// the table has to render, including the columns that can be missing.
const LISTABLE: &str = r#"{
  "vendorDependencies": {
    "React": {
      "version": "v18.2.0",
      "repository": "https://github.com/facebook/react",
      "files": ["README.md"]
    },
    "youtube-music": {
      "version": "v3.3.1",
      "repository": "https://github.com/th-ch/youtube-music",
      "files": ["LICENSE"]
    },
    "bare": { "files": ["x"] }
  }
}"#;

#[test]
fn config_prints_the_resolved_path_and_nothing_else() {
    let dir = project(LISTABLE);
    let expected = resolved_config(dir.path());
    for args in [vec!["config"], vec!["cfg"]] {
        let out = vendor(dir.path(), &args);
        assert_eq!(stdout(&out), expected, "stdout for `vendor {args:?}`");
        assert_eq!(stderr(&out), "", "stderr for `vendor {args:?}`");
        assert_eq!(code(&out), 0, "exit code for `vendor {args:?}`");
    }
}

#[test]
fn config_names_the_file_the_config_option_points_at() {
    let dir = project(LISTABLE);
    let elsewhere = tempfile::tempdir().unwrap();
    let folder = dir.path().to_string_lossy().into_owned();
    let expected = resolved_config(dir.path());

    for args in [
        vec!["-c", &folder, "config"],
        vec!["config", "--config", &folder],
    ] {
        let out = vendor(elsewhere.path(), &args);
        assert_eq!(stdout(&out), expected, "stdout for `vendor {args:?}`");
        assert_eq!(code(&out), 0, "exit code for `vendor {args:?}`");
    }
}

/// The path is what you ask for when the file no longer loads, so it must not need parsing.
#[test]
fn config_answers_for_a_config_that_does_not_parse() {
    let dir = project("{ not json at all");

    let out = vendor(dir.path(), &["config"]);
    assert_eq!(stdout(&out), resolved_config(dir.path()));
    assert_eq!(code(&out), 0);

    // `list` reads the file, so the same project still reports the parse failure.
    let out = vendor(dir.path(), &["list"]);
    assert!(stderr(&out).contains("Failed to parse"), "{}", stderr(&out));
    assert_eq!(code(&out), 1);
}

#[test]
fn a_missing_config_is_reported_by_config_too() {
    let dir = tempfile::tempdir().unwrap();
    let out = vendor(dir.path(), &["config"]);
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).contains("No configuration file found"));
    assert_eq!(code(&out), 1);
}

fn url_project(locked: bool) -> tempfile::TempDir {
    project(
        &serde_json::json!({ "vendorDependencies": { "tool": {
            "url": "https://x.io/t", "version": "1", "locked": locked, "files": [{ "{url}": "t" }],
        } } })
        .to_string(),
    )
}

#[test]
fn add_refuses_a_name_held_by_a_url_dependency_on_github() {
    // The url names the same repository, but it is still a url entry: adding a repository to it
    // would leave both keys set.
    let dir = project(
        &serde_json::json!({ "vendorDependencies": { "tool": {
            "url": "https://github.com/owner/tool/releases/download/{tag}", "version": "v1",
            "files": [{ "{url}/t": "t" }],
        } } })
        .to_string(),
    );
    let out = vendor(
        dir.path(),
        &[
            "add",
            "owner/tool",
            "-f",
            "LICENSE",
            "--dry-run",
            "--offline",
        ],
    );
    assert!(
        stderr(&out).contains("'tool' already vendors"),
        "{}{}",
        stdout(&out),
        stderr(&out)
    );
}

#[test]
fn list_shows_the_url_of_a_url_dependency() {
    let dir = url_project(false);
    let out = stdout(&vendor(dir.path(), &["list"]));
    let row = out
        .lines()
        .find(|line| line.starts_with("tool"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(row.contains("https://x.io/t"), "{out}");
}

#[test]
fn update_does_not_ask_a_url_dependency_for_a_repository() {
    let dir = url_project(true);
    let err = stderr(&vendor(dir.path(), &["update", "tool"]));
    assert!(
        err.contains("Dependency tool is locked and cannot be upgraded"),
        "{err}"
    );
}

#[test]
fn update_validates_a_url_dependency_before_downloading() {
    let dir = project(
        &serde_json::json!({ "vendorDependencies": { "tool": {
            "url": "https://x.io/t", "files": ["{url}"],
        } } })
        .to_string(),
    );
    let err = stderr(&vendor(dir.path(), &["update", "tool"]));
    assert!(err.contains("needs an output name"), "{err}");
}

#[test]
fn add_refuses_a_name_held_by_a_url_dependency() {
    let dir = url_project(false);
    let out = vendor(dir.path(), &["add", "owner/tool", "-f", "LICENSE"]);
    assert!(
        stderr(&out).contains("'tool' already vendors https://x.io/t"),
        "{}",
        stderr(&out)
    );
    let config = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
    assert!(!config.contains("repository"), "{config}");
}

#[test]
fn list_prints_a_column_per_field_in_config_order() {
    let dir = project(LISTABLE);
    let expected = "\u{1b}[36mNAME           VERSION  SOURCE\u{1b}[0m
React          v18.2.0  https://github.com/facebook/react
youtube-music  v3.3.1   https://github.com/th-ch/youtube-music
bare           -        -
";

    // Every spelling is the same command.
    for args in [
        vec!["list"],
        vec!["ls"],
        vec!["config", "list"],
        vec!["cfg", "ls"],
    ] {
        let out = vendor(dir.path(), &args);
        assert_eq!(stdout(&out), expected, "stdout for `vendor {args:?}`");
        assert_eq!(stderr(&out), "", "stderr for `vendor {args:?}`");
        assert_eq!(code(&out), 0, "exit code for `vendor {args:?}`");
    }
}

#[test]
fn list_adds_a_type_column_only_when_a_dependency_runs_an_installer() {
    let dir = project(
        r#"{ "vendorDependencies": {
            "fd": { "version": "v10.0.0", "repository": "https://github.com/sharkdp/fd", "files": ["fd"] },
            "qbittorrent": { "version": "release-5.3.1", "repository": "https://github.com/qbittorrent/qBittorrent",
                "files": ["{release}/qbittorrent_{version}_x64_setup.exe"], "install": "installer" }
        } }"#,
    );
    let expected = "\u{1b}[36mNAME         VERSION        TYPE       SOURCE\u{1b}[0m
fd           v10.0.0        -          https://github.com/sharkdp/fd
qbittorrent  release-5.3.1  installer  https://github.com/qbittorrent/qBittorrent
";
    let out = vendor(dir.path(), &["list"]);
    assert_eq!(stdout(&out), expected, "{}", stderr(&out));
}

#[test]
fn listing_an_empty_config_says_so_rather_than_printing_a_bare_header() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor(dir.path(), &["list"]);
    assert!(
        stdout(&out).contains("no dependencies in"),
        "{}",
        stdout(&out)
    );
    assert!(!stdout(&out).contains("NAME"));
    assert_eq!(code(&out), 0);
}

/// `-h` anywhere under `config` reaches the one page that documents all three forms, and so does
/// `vendor help config`.
#[test]
fn config_help_is_reachable_from_every_form() {
    let dir = project(LISTABLE);
    let expected = stdout(&vendor(dir.path(), &["config", "-h"]));

    assert!(
        expected.starts_with("Usage: vendor config|cfg [options] [command]"),
        "{expected}"
    );
    assert!(expected.contains("  edit [editor]  Open the config file in an editor"));
    assert!(expected.contains("  list|ls        List the dependencies in the config file"));

    for args in [
        vec!["config", "--help"],
        vec!["config", "edit", "-h"],
        vec!["config", "list", "--help"],
        vec!["cfg", "-h"],
        vec!["cfg", "ls", "--help"],
        vec!["help", "config"],
        vec!["help", "cfg"],
    ] {
        let out = vendor(dir.path(), &args);
        assert_eq!(stdout(&out), expected, "stdout for `vendor {args:?}`");
        assert_eq!(code(&out), 0, "exit code for `vendor {args:?}`");
    }
}

#[test]
fn list_help_is_reachable_from_every_form() {
    let dir = project(LISTABLE);
    let expected = stdout(&vendor(dir.path(), &["list", "-h"]));
    assert!(
        expected.starts_with("Usage: vendor list|ls [options]"),
        "{expected}"
    );
    for args in [vec!["ls", "-h"], vec!["help", "list"], vec!["help", "ls"]] {
        assert_eq!(
            stdout(&vendor(dir.path(), &args)),
            expected,
            "stdout for `vendor {args:?}`"
        );
    }
}

#[test]
fn a_config_subcommand_that_does_not_exist_is_worded_like_any_unknown_command() {
    let dir = project(LISTABLE);
    for (args, message) in [
        (
            vec!["config", "frobnicate"],
            "error: unknown command 'frobnicate'\n",
        ),
        (
            vec!["config", "edit", "one", "two"],
            "error: too many arguments for 'config'. Expected 2 arguments but got 3.\n",
        ),
        (
            vec!["list", "extra"],
            "error: too many arguments for 'list'. Expected 0 arguments but got 1.\n",
        ),
    ] {
        let out = vendor(dir.path(), &args);
        assert_eq!(stderr(&out), message, "stderr for `vendor {args:?}`");
        assert_eq!(code(&out), 1, "exit code for `vendor {args:?}`");
    }
}

/// An editor named on the command line is what was asked for, so it is run against the resolved
/// path and its failures are reported rather than routed around.
#[test]
fn config_edit_runs_the_editor_it_is_given() {
    let dir = project(LISTABLE);
    let stamp = dir.path().join("opened.txt");
    let editor = fake_editor(dir.path(), "editor", &stamp);

    let out = vendor(dir.path(), &["config", "edit", &editor]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        opened_path(&stamp).ends_with("vendor.json"),
        "editor was passed {:?}",
        opened_path(&stamp)
    );
}

#[test]
fn an_editor_that_was_asked_for_by_name_never_falls_through() {
    let dir = project(LISTABLE);
    let stamp = dir.path().join("opened.txt");
    let fallback = fake_editor(dir.path(), "fallback", &stamp);

    // Cannot be started at all.
    let out = vendor_with_editor(
        dir.path(),
        &fallback,
        &["config", "edit", "no-editor-a1b2c3"],
    );
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("could not run the editor given (no-editor-a1b2c3)"),
        "{}",
        stderr(&out)
    );
    assert!(!stamp.exists(), "$EDITOR ran anyway");

    // Started, and reported failure.
    let refuses = failing_editor(dir.path());
    let out = vendor_with_editor(dir.path(), &fallback, &["config", "edit", &refuses]);
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("could not run the editor given"),
        "{}",
        stderr(&out)
    );
    assert!(!stamp.exists(), "$EDITOR ran anyway");
}

/// `$EDITOR` describes the session rather than this command, so a value that will not start is a
/// warning on the way to the last candidate - but one that runs and refuses has had the file.
#[test]
fn edit_with_no_editor_named_uses_the_environment() {
    let dir = project(LISTABLE);
    let stamp = dir.path().join("opened.txt");
    let editor = fake_editor(dir.path(), "editor", &stamp);

    let out = vendor_with_editor(dir.path(), &editor, &["config", "edit"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(opened_path(&stamp).ends_with("vendor.json"));

    let refuses = failing_editor(dir.path());
    let out = vendor_with_editor(dir.path(), &refuses, &["config", "edit"]);
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("$EDITOR"), "{}", stderr(&out));
}

/// Runs the binary with `EDITOR` set, which [`vendor`] deliberately does not do.
fn vendor_with_editor(dir: &Path, editor: &str, args: &[&str]) -> Output {
    command(dir, args)
        .env("EDITOR", editor)
        .output()
        .expect("running the vendor binary")
}

/// The path a fake editor recorded, without the quoting `cmd` adds.
fn opened_path(stamp: &Path) -> String {
    std::fs::read_to_string(stamp)
        .expect("the editor recorded its argument")
        .trim()
        .trim_matches('"')
        .to_owned()
}

/// Writes a script that records the path it was handed, and returns the command that runs it.
///
/// A real editor would block on a terminal, so the test supplies one that does not: it is the
/// launch and the argument that are under test, not what an editor does with them.
fn fake_editor(dir: &Path, name: &str, stamp: &Path) -> String {
    script(
        dir,
        name,
        &if cfg!(windows) {
            format!("@echo %1> \"{}\"\r\n", stamp.display())
        } else {
            format!("#!/bin/sh\nprintf '%s' \"$1\" > \"{}\"\n", stamp.display())
        },
    )
}

/// An editor that starts and then reports failure - `vim` closed with `:cq`.
fn failing_editor(dir: &Path) -> String {
    script(
        dir,
        "refuses",
        if cfg!(windows) {
            "@exit /b 3\r\n"
        } else {
            "#!/bin/sh\nexit 3\n"
        },
    )
}

fn script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(format!(
        "{name}{}",
        if cfg!(windows) { ".bat" } else { ".sh" }
    ));
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------------------
// Offline behaviour driven by the lockfile
// ---------------------------------------------------------------------------------------

/// A project whose lockfile and files already agree with the config, so no request is made.
const UP_TO_DATE_ONE_LOCKED: &str =
    "\u{1b}[36mINFO: Everything is up to date (1 locked)\u{1b}[0m\n";
const ALREADY_IN_SYNC: &str = "\u{1b}[36mINFO: Already in sync\u{1b}[0m\n";

fn up_to_date_project() -> tempfile::TempDir {
    let dir = project(
        r#"{
  "vendorDependencies": {
    "Coloris": {
      "version": "v0.18.0",
      "repository": "https://github.com/mdbassit/Coloris",
      "files": ["dist/coloris.min.js", {"LICENSE": "COLORIS_LICENSE"}]
    }
  }
}
"#,
    );
    let folder = dir.path().join("vendor").join("Coloris");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("coloris.min.js"), "// js\n").unwrap();
    std::fs::write(folder.join("COLORIS_LICENSE"), "MIT\n").unwrap();
    std::fs::write(
        folder.join("vendor-lock.json"),
        r#"{
  "Coloris": {
    "repository": "https://github.com/mdbassit/Coloris",
    "version": "v0.18.0",
    "files": {
      "dist/coloris.min.js": "coloris.min.js",
      "LICENSE": "COLORIS_LICENSE"
    }
  }
}
"#,
    )
    .unwrap();
    dir
}

#[test]
fn sync_says_once_that_it_is_already_in_sync() {
    let dir = up_to_date_project();
    let out = vendor(dir.path(), &["sync"]);
    assert_eq!(stdout(&out), ALREADY_IN_SYNC);
    assert_eq!(code(&out), 0);
}

#[test]
fn update_says_once_that_nothing_changed() {
    let dir = project_with_lock(&format!("{{{LIVE_ENTRY}}}"), &["one"]);
    let out = vendor(dir.path(), &["update"]);
    assert_eq!(stdout(&out), UP_TO_DATE_ONE_LOCKED);
    assert_eq!(code(&out), 0);
}

#[test]
fn outdated_says_once_that_nothing_is_outdated() {
    let dir = project_with_lock(&format!("{{{LIVE_ENTRY}}}"), &["one"]);
    let out = vendor(dir.path(), &["outdated"]);
    assert_eq!(stdout(&out), UP_TO_DATE_ONE_LOCKED);
    assert_eq!(code(&out), 0);
}

#[test]
fn plain_is_accepted_on_either_side_of_the_subcommand() {
    // The output is already plain here - a test harness has no terminal - so what this pins is
    // that the flag parses in both positions and changes nothing else.
    for args in [
        vec!["sync", "--plain"],
        vec!["sync", "-p"],
        vec!["--plain", "sync"],
        vec!["-p", "sync"],
    ] {
        let dir = up_to_date_project();
        let out = vendor(dir.path(), &args);
        assert_eq!(
            stdout(&out),
            ALREADY_IN_SYNC,
            "stdout for `vendor {args:?}`"
        );
        assert_eq!(stderr(&out), "", "stderr for `vendor {args:?}`");
        assert_eq!(code(&out), 0, "exit code for `vendor {args:?}`");
    }
}

// ---------------------------------------------------------------------------------------
// Inheriting from a neighbouring entry
// ---------------------------------------------------------------------------------------

/// A config already vendoring `repository` under the name `first`.
fn neighbour_project(entry: &str) -> tempfile::TempDir {
    project(&format!(
        r#"{{"vendorDependencies":{{"first":{{{entry}}}}}}}"#
    ))
}

/// The neighbour the surprising case needs: a repository, a version and files.
fn described_neighbour(repository: &str) -> tempfile::TempDir {
    neighbour_project(&format!(
        r#""repository":"{repository}","version":"v1.0.0","files":["LICENSE"]"#
    ))
}

/// A repository nothing will be fetched from - every test here stops at `--dry-run`, which is
/// what keeps the warning decision checkable without a request.
const NEIGHBOURED: &str = "https://github.com/vendorfiles-rs-tests/not-a-real-repository";

#[test]
fn adding_a_second_name_for_one_repository_says_it_is_inheriting() {
    let dir = described_neighbour(NEIGHBOURED);

    let out = vendor(
        dir.path(),
        &["add", NEIGHBOURED, "--dry-run", "--offline", "-n", "second"],
    );
    let warning = stderr(&out);

    assert_eq!(code(&out), 0, "stderr: {warning}");
    assert!(warning.contains("'first' already vendors"), "{warning}");
    assert!(warning.contains("inherits its files."), "{warning}");
    assert!(warning.contains("--files"), "{warning}");
}

#[test]
fn a_second_name_borrows_only_the_files() {
    let dir = neighbour_project(&format!(
        r#""repository":"{NEIGHBOURED}","version":"v1.0.0","files":["LICENSE"],
           "vendorFolder":"./vendor/first","locked":true"#
    ));

    let out = vendor(
        dir.path(),
        &["add", NEIGHBOURED, "--dry-run", "--offline", "-n", "second"],
    );
    let report = stdout(&out);

    assert!(report.contains("LICENSE"), "{report}");
    for setting in ["version", "first", "locked"] {
        assert!(!report.contains(setting), "{report}");
    }

    // With its own files it borrows nothing, so there is nothing to warn about.
    let args = [
        "add",
        NEIGHBOURED,
        "--dry-run",
        "--offline",
        "-n",
        "second",
        "-f",
        "README.md",
    ];
    let out = vendor(dir.path(), &args);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(
        !stderr(&out).contains("already vendors"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn re_adding_the_same_name_says_nothing() {
    // Updating an entry under its own name is ordinary, not a surprise: `first` is not a
    // neighbour of itself.
    let dir = described_neighbour(NEIGHBOURED);

    let out = vendor(
        dir.path(),
        &["add", NEIGHBOURED, "--dry-run", "--offline", "-n", "first"],
    );
    assert!(
        !stderr(&out).contains("already vendors"),
        "its own entry is not a neighbour: {}",
        stderr(&out)
    );
}

#[test]
fn a_neighbour_with_nothing_to_give_is_not_mentioned_before_the_error() {
    // No files anywhere, so the command fails asking for them. Warning first about files it never
    // borrowed would be the worst of both.
    let dir = neighbour_project(&format!(r#""repository":"{NEIGHBOURED}""#));

    let out = vendor(
        dir.path(),
        &["add", NEIGHBOURED, "--dry-run", "--offline", "-n", "second"],
    );
    assert_ne!(code(&out), 0);
    assert!(
        !stderr(&out).contains("already vendors"),
        "nothing was inherited: {}",
        stderr(&out)
    );
}

#[test]
fn a_known_name_does_not_move_the_entry_already_under_it() {
    let dir = project(
        r#"{"vendorDependencies":{"vendorfiles-rs":{
            "repository":"https://github.com/Araxeus/vendorfiles-rs",
            "version":"v1.0.0",
            "files":["LICENSE"]
        }}}"#,
    );

    let out = vendor(dir.path(), &["add", "vendor", "--dry-run", "--offline"]);

    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(!stdout(&out).contains("vendorFolder"), "{}", stdout(&out));
    assert!(!stdout(&out).contains("alias"), "{}", stdout(&out));
}

#[test]
fn add_vendor_writes_its_aliases() {
    let dir = project(r#"{ "vendorDependencies": {} }"#);
    let out = vendor(dir.path(), &["add", "vendor", "--dry-run", "--offline"]);
    let printed = stdout(&out);
    assert!(
        printed.contains("vendorfiles-rs would be added to "),
        "{printed}{}",
        stderr(&out)
    );
    assert!(printed.contains(r#""alias": ["#), "{printed}");
    assert!(
        printed.contains(r#""vendorfiles""#) && printed.contains(r#""vendor""#),
        "{printed}"
    );
}

#[test]
fn adding_a_vendored_repository_without_a_name_stops_before_writing() {
    let pinned = format!("{NEIGHBOURED}@v1.0.0");
    for args in [
        vec!["add", NEIGHBOURED],
        vec!["add", pinned.as_str()],
        vec!["add", NEIGHBOURED, "-f", "README.md"],
        vec!["add", NEIGHBOURED, "--dry-run", "--offline"],
        // Any spelling of the repository finds the entry.
        vec!["add", "VENDORFILES-RS-TESTS/Not-A-Real-Repository"],
        vec![
            "add",
            "https://www.github.com/vendorfiles-rs-tests/not-a-real-repository",
        ],
    ] {
        let dir = described_neighbour(NEIGHBOURED);
        let config = dir.path().join("vendor.json");
        let before = std::fs::read_to_string(&config).unwrap();

        let out = vendor(dir.path(), &args);

        assert_ne!(code(&out), 0, "exit code for `vendor {args:?}`");
        let said = stderr(&out);
        assert!(said.contains("already vendored as 'first'"), "{said}");
        assert!(said.contains("vendor update first"), "{said}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
        assert!(!dir.path().join("vendor").exists(), "{args:?} wrote files");
    }
}

#[test]
fn a_locked_entry_is_not_sent_to_update() {
    let dir = neighbour_project(&format!(
        r#""repository":"{NEIGHBOURED}","version":"v1.0.0","files":["LICENSE"],"locked":true"#
    ));

    let out = vendor(dir.path(), &["add", NEIGHBOURED, "--dry-run", "--offline"]);
    let said = stderr(&out);

    assert!(said.contains("'first' is locked"), "{said}");
    assert!(!said.contains("vendor update"), "{said}");
}

#[test]
fn adding_to_a_locked_entry_stops_before_writing() {
    for args in [
        vec!["add", NEIGHBOURED, "--dry-run", "--offline"],
        vec![
            "add",
            NEIGHBOURED,
            "-f",
            "README.md",
            "--dry-run",
            "--offline",
        ],
        vec!["add", NEIGHBOURED, "-n", "not-a-real-repository"],
        vec![
            "add",
            "https://github.com/vendorfiles-rs-tests/not-a-real-repository@v2.0.0",
        ],
    ] {
        let dir = project(&format!(
            r#"{{"vendorDependencies":{{"not-a-real-repository":{{
                "repository":"{NEIGHBOURED}","version":"v1.0.0","files":["LICENSE"],"locked":true
            }}}}}}"#
        ));
        let config = dir.path().join("vendor.json");
        let before = std::fs::read_to_string(&config).unwrap();

        let out = vendor(dir.path(), &args);

        assert_ne!(code(&out), 0, "exit code for `vendor {args:?}`");
        let said = stderr(&out);
        assert!(said.contains("not-a-real-repository is locked"), "{said}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
        assert!(!dir.path().join("vendor").exists(), "{args:?} wrote files");
    }
}

#[test]
fn a_name_holding_another_repository_stops_before_writing() {
    let other = "https://github.com/someone-else/not-a-real-repository";
    for args in [
        vec!["add", NEIGHBOURED, "-f", "README.md"],
        vec!["add", NEIGHBOURED, "-n", "not-a-real-repository"],
        vec!["add", NEIGHBOURED, "--dry-run", "--offline"],
    ] {
        let dir = project(&format!(
            r#"{{"vendorDependencies":{{"not-a-real-repository":{{
                "repository":"{other}","version":"v1.0.0","files":["LICENSE"]
            }}}}}}"#
        ));
        let config = dir.path().join("vendor.json");
        let before = std::fs::read_to_string(&config).unwrap();

        let out = vendor(dir.path(), &args);

        assert_ne!(code(&out), 0, "exit code for `vendor {args:?}`");
        let said = stderr(&out);
        assert!(
            said.contains(&format!("'not-a-real-repository' already vendors {other}")),
            "{said}"
        );
        assert!(said.contains("-n <name>"), "{said}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
        assert!(!dir.path().join("vendor").exists(), "{args:?} wrote files");
    }
}

/// A registry with one program, written next to the project.
fn registry(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("registry.yml");
    std::fs::write(
        &path,
        r#"
version: 3
programs:
  fd:
    aliases: [fdfind]
    description: "Fast, user-friendly alternative to find"
    repository: https://github.com/sharkdp/fd
    asset: "{release}/fd-v{version}-{target}{ext}"
    member: "fd-v{version}-{target}/fd{exe}"
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
      windows-aarch64: aarch64-pc-windows-msvc
      macos-aarch64: aarch64-apple-darwin
      linux-x86_64: x86_64-unknown-linux-gnu
      linux-aarch64: aarch64-unknown-linux-gnu
  ripgrep:
    aliases: [rg]
    description: "Fast recursive search through file contents, like grep"
    repository: https://github.com/BurntSushi/ripgrep
    asset: "{release}/ripgrep-{version}-{target}{ext}"
    member: "ripgrep-{version}-{target}/rg{exe}"
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
      windows-aarch64: aarch64-pc-windows-msvc
      macos-aarch64: aarch64-apple-darwin
      linux-x86_64: x86_64-unknown-linux-gnu
      linux-aarch64: aarch64-unknown-linux-gnu
  plan9-tool:
    description: "Only built for a platform no test runs on"
    repository: https://github.com/example/plan9-tool
    targets:
      plan9-x86_64:
        asset: "{release}/plan9-tool"
  urltool:
    aliases: [ut]
    description: "A program served from its own website"
    url: https://x.io/dl/v{version}
    latest: https://x.io/latest
    targets:
      windows-x86_64: { asset: "{url}/urltool.exe", as: urltool.exe }
      windows-aarch64: { asset: "{url}/urltool.exe", as: urltool.exe }
      macos-aarch64: { asset: "{url}/urltool", as: urltool }
      macos-x86_64: { asset: "{url}/urltool", as: urltool }
      linux-x86_64: { asset: "{url}/urltool", as: urltool }
      linux-aarch64: { asset: "{url}/urltool", as: urltool }
  pagetool:
    description: "A program whose url is the download itself"
    url: https://x.io/pagetool
    targets:
      windows-x86_64: { asset: "{url}", as: pagetool }
      windows-aarch64: { asset: "{url}", as: pagetool }
      macos-aarch64: { asset: "{url}", as: pagetool }
      macos-x86_64: { asset: "{url}", as: pagetool }
      linux-x86_64: { asset: "{url}", as: pagetool }
      linux-aarch64: { asset: "{url}", as: pagetool }
  skilltool:
    description: "A file that works in one folder only"
    repository: https://github.com/example/skills
    path: skills/tool/SKILL.md
    hashVersionFile: true
    vendorFolder: ~/.agent/skills/tool
  setuptool:
    description: "A desktop program that ships a setup"
    repository: https://github.com/example/setuptool
    install: installer
    targets:
      windows-x86_64: { asset: "{release}/setuptool-setup.exe" }
"#,
    )
    .expect("writing the registry");
    path
}

/// Runs the binary with a registry of our own and no network reachable through it.
fn vendor_with_registry(dir: &Path, args: &[&str]) -> Output {
    let registry = registry(dir);
    command(dir, args)
        .env("VENDOR_REGISTRY", &registry)
        .output()
        .expect("running the vendor binary")
}

#[test]
fn registry_program_uses_its_own_files_when_a_repository_is_shared() {
    let dir = project(
        r#"{"vendorDependencies":{"other":{"repository":"https://github.com/example/skills","files":["other.txt"]}}}"#,
    );
    let out = vendor_with_registry(dir.path(), &["add", "skilltool", "--dry-run", "--offline"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stdout(&out).contains("skills/tool/SKILL.md"));
    assert!(!stdout(&out).contains("other.txt"));
}

#[test]
fn update_takes_an_alias() {
    let dir = project(
        r#"{"vendorDependencies":{"tool":{"url":"https://x.io/t","version":"1","locked":true,"files":"t","alias":"tl"}}}"#,
    );
    let err = stderr(&vendor(dir.path(), &["update", "tl"]));
    assert!(
        err.contains("Dependency tool is locked and cannot be upgraded"),
        "{err}"
    );
}

#[test]
fn uninstall_takes_an_alias() {
    let dir = project(
        r#"{"vendorDependencies":{"tool":{"url":"https://x.io/t","version":"1","files":"t","alias":["tl"]}}}"#,
    );
    let out = vendor(dir.path(), &["uninstall", "tl", "--keep"]);
    assert!(stdout(&out).contains("from config, kept"));
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let config = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
    assert!(!config.contains("\"tool\""), "{config}");
}

#[test]
fn a_registry_folder_outranks_the_default_block() {
    let dir = project(r#"{"default":{"vendorFolder":"./bin"},"vendorDependencies":{}}"#);
    let out = vendor_with_registry(dir.path(), &["add", "skilltool", "--dry-run", "--offline"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let printed = stdout(&out);
    assert!(
        printed.contains(r#""vendorFolder": "~/.agent/skills/tool""#),
        "{printed}"
    );
}

#[test]
fn add_by_alias_reuses_the_entry_it_names() {
    let dir = project(
        r#"{"vendorDependencies":{"ripgrep":{"repository":"https://github.com/BurntSushi/ripgrep","version":"14.0.0","files":["rg"],"alias":"rg"}}}"#,
    );
    let out = vendor_with_registry(dir.path(), &["add", "rg", "--dry-run", "--offline"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let printed = stdout(&out);
    assert!(
        printed.contains("ripgrep 14.0.0 would be added to "),
        "{printed}"
    );
    assert!(!printed.contains("\"rg\": {"), "{printed}");
}

#[test]
fn add_by_alias_means_the_entry_the_alias_names() {
    // Offline only through the swap, since `vf` alone would go to the GitHub search.
    let dir = project(
        r#"{"vendorDependencies":{"vendorfiles-rs":{
            "repository":"https://github.com/Araxeus/vendorfiles-rs",
            "version":"v1.0.0","files":["LICENSE"],"alias":"vf"
        }}}"#,
    );
    let out = vendor_with_registry(dir.path(), &["add", "vf", "--dry-run", "--offline"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        stdout(&out).contains("vendorfiles-rs v1.0.0 would be added to "),
        "{}",
        stdout(&out)
    );
}

#[test]
fn add_refuses_a_name_that_is_another_entrys_alias() {
    let dir = project(
        r#"{"vendorDependencies":{"tool":{"url":"https://x.io/t","files":"t","alias":"other"}}}"#,
    );
    let err = stderr(&vendor(
        dir.path(),
        &[
            "add",
            "owner/repo",
            "-n",
            "other",
            "-f",
            "LICENSE",
            "--dry-run",
            "--offline",
        ],
    ));
    assert!(
        err.contains("'other' is already an alias of 'tool'"),
        "{err}"
    );
    assert!(!err.contains("Pass -n"), "{err}");
}

#[test]
fn add_writes_the_registry_aliases() {
    let dir = project(r#"{ "vendorDependencies": {} }"#);
    let out = vendor_with_registry(dir.path(), &["add", "rg", "--dry-run", "--offline"]);
    assert!(
        stdout(&out).contains(r#""alias": "rg""#),
        "{}{}",
        stdout(&out),
        stderr(&out)
    );
}

#[test]
fn add_leaves_out_a_registry_alias_the_config_already_uses() {
    let dir = project(r#"{"vendorDependencies":{"fdfind":{"url":"https://x.io/t","files":"t"}}}"#);
    let out = vendor_with_registry(dir.path(), &["add", "fd", "--dry-run", "--offline"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(!stdout(&out).contains("alias"), "{}", stdout(&out));
}

#[test]
fn add_writes_a_url_program_s_registry_aliases() {
    let dir = project(r#"{ "vendorDependencies": {} }"#);
    let out = vendor_with_registry(dir.path(), &["add", "urltool", "--dry-run", "--offline"]);
    assert!(
        stdout(&out).contains(r#""alias": "ut""#),
        "{}{}",
        stdout(&out),
        stderr(&out)
    );
}

#[test]
fn add_writes_a_url_entry_for_a_url_program() {
    let dir = project(r#"{ "vendorDependencies": {} }"#);
    let out = vendor_with_registry(dir.path(), &["add", "urltool", "--dry-run", "--offline"]);
    let printed = stdout(&out);
    assert!(
        printed.contains(r#""url": "https://x.io/dl/v{version}""#),
        "{printed}{}",
        stderr(&out)
    );
    assert!(
        printed.contains(r#""latest": "https://x.io/latest""#),
        "{printed}"
    );
    assert!(!printed.contains("repository"), "{printed}");
}

#[test]
fn add_writes_the_short_files_form_for_a_bare_url_asset() {
    let dir = project(r#"{ "vendorDependencies": {} }"#);
    let out = vendor_with_registry(dir.path(), &["add", "pagetool", "--dry-run", "--offline"]);
    let printed = stdout(&out);
    assert!(
        printed.contains(r#""files": "pagetool""#),
        "{printed}{}",
        stderr(&out)
    );
}

#[test]
fn add_refuses_to_put_a_url_program_over_a_github_entry() {
    let dir = project(
        r#"{ "vendorDependencies": { "urltool": {
        "repository": "https://github.com/a/urltool", "files": ["x"] } } }"#,
    );
    let err = stderr(&vendor_with_registry(
        dir.path(),
        &["add", "urltool", "--dry-run", "--offline"],
    ));
    assert!(
        err.contains("'urltool' already vendors https://github.com/a/urltool"),
        "{err}"
    );
}

// ---------------------------------------------------------------------------------------
// `search` and `add --list`
// ---------------------------------------------------------------------------------------

#[test]
fn search_lists_every_program_without_a_config() {
    // The registry is not the project's, so there is no config here at all.
    let dir = tempfile::tempdir().expect("temp dir");
    let out = vendor_with_registry(dir.path(), &["search"]);
    let printed = stdout(&out);

    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(printed.contains("NAME"), "{printed}");
    assert!(printed.contains("fdfind"), "{printed}");
    assert!(
        printed.find("fd ") < printed.find("ripgrep"),
        "listed by name: {printed}"
    );
}

#[test]
fn search_matches_aliases_and_descriptions() {
    let dir = tempfile::tempdir().expect("temp dir");

    let by_alias = stdout(&vendor_with_registry(dir.path(), &["search", "rg"]));
    assert!(by_alias.contains("ripgrep"), "{by_alias}");
    assert!(!by_alias.contains("fdfind"), "{by_alias}");

    let by_description = stdout(&vendor_with_registry(dir.path(), &["search", "GREP"]));
    assert!(by_description.contains("ripgrep"), "{by_description}");

    let by_two_words = stdout(&vendor_with_registry(
        dir.path(),
        &["search", "fast", "find"],
    ));
    assert!(by_two_words.contains("fdfind"), "{by_two_words}");
    assert!(!by_two_words.contains("ripgrep"), "{by_two_words}");
}

#[test]
fn search_marks_a_program_this_machine_cannot_install() {
    let dir = tempfile::tempdir().expect("temp dir");
    let printed = stdout(&vendor_with_registry(dir.path(), &["search", "plan9"]));
    assert!(printed.contains("plan9-tool"), "{printed}");
    assert!(
        printed.contains("(no ") && printed.contains(" build)"),
        "{printed}"
    );

    let available = stdout(&vendor_with_registry(dir.path(), &["search", "fd"]));
    assert!(!available.contains("(no "), "{available}");
}

#[test]
fn search_marks_a_program_that_runs_an_installer() {
    let dir = tempfile::tempdir().expect("temp dir");
    let printed = stdout(&vendor_with_registry(dir.path(), &["search", "setup"]));
    let row = printed
        .lines()
        .find(|line| line.contains("setuptool"))
        .unwrap_or_else(|| panic!("{printed}"));
    // Installers run on Windows only, so elsewhere the row says the host has no build instead.
    if cfg!(windows) {
        assert!(
            row.contains("(installer)") || row.contains("(installer, no "),
            "{row}"
        );
    } else {
        assert!(!row.contains("installer"), "{row}");
    }

    let plain = stdout(&vendor_with_registry(dir.path(), &["search", "fd"]));
    assert!(!plain.contains("installer"), "{plain}");
}

#[test]
fn search_says_so_when_nothing_matches() {
    let dir = tempfile::tempdir().expect("temp dir");
    let out = vendor_with_registry(dir.path(), &["search", "kubernetes"]);
    assert_eq!(code(&out), 0);
    assert!(
        stdout(&out).contains("no program in the registry matches 'kubernetes'"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn add_list_is_search() {
    // No source needed, and any given become the search terms.
    let dir = tempfile::tempdir().expect("temp dir");
    for (list, search) in [
        (vec!["add", "--list"], vec!["search"]),
        (vec!["install", "--list", "rg"], vec!["search", "rg"]),
    ] {
        let listed = vendor_with_registry(dir.path(), &list);
        assert_eq!(code(&listed), 0, "stderr: {}", stderr(&listed));
        assert_eq!(
            stdout(&listed),
            stdout(&vendor_with_registry(dir.path(), &search))
        );
    }
}

#[test]
fn add_without_a_source_or_list_is_still_refused() {
    let dir = project("{}");
    let out = vendor_with_registry(dir.path(), &["add"]);
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("missing required argument 'url/name'"),
        "{}",
        stderr(&out)
    );
}

// ---------------------------------------------------------------------------------------
// `--dry-run`, which is also how the registry path is covered without a network
// ---------------------------------------------------------------------------------------

#[test]
fn a_dry_run_reports_the_registry_entry_and_writes_nothing() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let before = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();

    let out = vendor_with_registry(dir.path(), &["add", "fd", "--dry-run", "--offline"]);
    let printed = stdout(&out);

    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    // The platform's own asset, with `{version}` left for the install to resolve.
    assert!(
        printed.contains("\"repository\": \"https://github.com/sharkdp/fd\""),
        "{printed}"
    );
    assert!(printed.contains("{release}/fd-v{version}-"), "{printed}");
    assert!(printed.contains("{version}"), "{printed}");
    assert!(printed.contains("would be added to "), "{printed}");
    assert!(
        printed.contains("nothing was downloaded or written"),
        "{printed}"
    );

    // Nothing touched: no config change, no vendor folder, no lockfile.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("vendor.json")).unwrap(),
        before
    );
    assert!(!dir.path().join("vendor").exists(), "a folder was created");
}

#[test]
fn a_dry_run_resolves_an_alias_to_its_canonical_name() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(dir.path(), &["add", "fdfind", "--dry-run", "--offline"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    // Keyed `fd`, the canonical name, not the alias that was typed.
    assert!(stdout(&out).contains("\"fd\": {"), "{}", stdout(&out));
}

#[test]
fn a_dry_run_of_an_unknown_name_never_reaches_the_network() {
    // Not in the registry and not a URL, so the only way on is a GitHub search - which must not
    // be attempted before `--files` is even satisfied.
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(
        dir.path(),
        &["add", "definitely-not-a-program", "--dry-run", "--offline"],
    );
    assert_ne!(code(&out), 0);
    assert!(
        stderr(&out).contains("--offline can't search GitHub for it. Name it as owner/repo"),
        "{}",
        stderr(&out)
    );
    assert!(!dir.path().join("vendor").exists());
}

#[test]
fn an_offline_dry_run_reads_only_the_cached_registry() {
    // A URL override would need the network, so offline refuses it rather than fetching.
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = command(dir.path(), &["add", "zzz", "--dry-run", "--offline"])
        .env("VENDOR_REGISTRY", "http://127.0.0.1:9/registry.yml")
        .output()
        .expect("running the vendor binary");
    assert_eq!(code(&out), 1);
    let err = stderr(&out);
    assert!(
        err.contains("VENDOR_REGISTRY is a URL, and --offline asks the network nothing"),
        "{err}"
    );
    assert!(err.contains("--offline can't search GitHub"), "{err}");
}

#[test]
fn a_near_miss_suggests_the_registry_name() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(dir.path(), &["add", "ripgreb", "--dry-run", "--offline"]);
    assert!(
        stdout(&out).contains("'ripgreb' is not in the program registry - did you mean ripgrep?"),
        "{}",
        stdout(&out)
    );
    // Only a hint: the name still needs a GitHub search, which offline refuses.
    assert_ne!(code(&out), 0);
}

#[test]
fn a_name_nothing_like_the_registry_gets_no_suggestion() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(
        dir.path(),
        &["add", "definitely-not-a-program", "--dry-run", "--offline"],
    );
    assert!(!stdout(&out).contains("did you mean"), "{}", stdout(&out));
}

// ---------------------------------------------------------------------------------------
// Several sources at once, and the version that moved into `source@version`
// ---------------------------------------------------------------------------------------

#[test]
fn a_dry_run_writes_the_entry_in_the_config_s_own_format() {
    for (file, config, expected) in [
        ("vendor.toml", "", "[vendorDependencies.fd]"),
        (
            "vendor.yml",
            "vendorDependencies: {}\n",
            "vendorDependencies:\n  fd:\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(file), config).unwrap();
        let out = vendor_with_registry(dir.path(), &["add", "fd", "--dry-run", "--offline"]);
        assert_eq!(code(&out), 0, "{file}: {}", stderr(&out));
        let printed = stdout(&out);
        assert!(printed.contains(expected), "{file}: {printed}");
        assert!(!printed.contains("\"fd\": {"), "{file}: {printed}");
    }
}

#[test]
fn a_dry_run_reports_every_source_it_was_given() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(dir.path(), &["add", "rg", "fd", "--dry-run", "--offline"]);
    let printed = stdout(&out);

    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(printed.contains("\"ripgrep\": {"), "{printed}");
    assert!(printed.contains("\"fd\": {"), "{printed}");
    // Reported in the order they were named, one entry at a time, with one footer.
    assert!(
        printed.find("ripgrep would be added to ") < printed.find("fd would be added to "),
        "{printed}"
    );
    assert_eq!(
        printed.matches("nothing was downloaded or written").count(),
        1,
        "{printed}"
    );
}

#[test]
fn a_source_that_fails_stops_the_ones_after_it() {
    // `definitely-not-a-program` needs a search, which cannot happen offline, so the run must
    // fail there rather than carrying on to `fd`.
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(
        dir.path(),
        &[
            "add",
            "definitely-not-a-program",
            "fd",
            "--dry-run",
            "--offline",
        ],
    );
    assert_ne!(code(&out), 0);
    assert!(
        !stdout(&out).contains("fd would be added to "),
        "the second source ran anyway: {}",
        stdout(&out)
    );
}

#[test]
fn a_version_after_an_at_sign_pins_the_entry() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(dir.path(), &["add", "fd@v10.0.0", "--dry-run", "--offline"]);
    let printed = stdout(&out);

    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(printed.contains(r#""version": "v10.0.0""#), "{printed}");
    // The name comes from the source half, not from the whole operand.
    assert!(printed.contains("\"fd\": {"), "{printed}");
}

#[test]
fn options_that_describe_one_entry_are_rejected_for_several_sources() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    for (args, expected) in [
        (
            vec!["add", "rg", "fd", "-n", "Both"],
            "-n or --name describes one dependency, so it cannot be used with more than one source",
        ),
        (
            vec!["add", "rg", "fd", "--name", "Both"],
            "-n or --name describes one dependency, so it cannot be used with more than one source",
        ),
        (
            vec!["add", "rg", "fd", "-f", "LICENSE"],
            "-f or --files describes one dependency, so it cannot be used with more than one \
             source",
        ),
    ] {
        let out = vendor_with_registry(dir.path(), &args);
        assert_eq!(
            stderr(&out),
            format!("\u{1b}[31mERROR: {expected}\u{1b}[0m\n"),
            "stderr for `vendor {args:?}`"
        );
        assert_eq!(code(&out), 1, "exit code for `vendor {args:?}`");
    }
}

#[test]
fn one_source_still_takes_those_options() {
    // The rejection above is about ambiguity, not about the options themselves.
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(
        dir.path(),
        &["add", "fd", "-n", "Mine", "--dry-run", "--offline"],
    );
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("\"Mine\": {"), "{}", stdout(&out));
}

#[test]
fn the_reference_versions_second_operand_is_named_as_a_mistake() {
    // `vendor add owner/repo v1.0.0` used to pin a version. Every operand is a source now, so
    // without this it would quietly search GitHub for a repository called `v1.0.0`.
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(dir.path(), &["add", "Araxeus/vendorfiles", "v1.0.0"]);

    assert_eq!(
        stderr(&out),
        "\u{1b}[31mERROR: 'v1.0.0' looks like a version, not a source. Did you mean \
         'Araxeus/vendorfiles@v1.0.0'?\u{1b}[0m\n"
    );
    assert_eq!(code(&out), 1);
}

#[test]
fn a_lone_version_shaped_source_is_left_to_the_search() {
    // Nothing in front of it to attach it to, so there is no `source@version` to suggest - and
    // a repository really could be named this.
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor_with_registry(dir.path(), &["add", "v1.0.0", "--dry-run", "--offline"]);
    assert_ne!(code(&out), 0);
    assert!(
        !stderr(&out).contains("looks like a version"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_missing_file_makes_sync_consider_the_dependency_stale() {
    let dir = up_to_date_project();
    std::fs::remove_file(dir.path().join("vendor/Coloris/COLORIS_LICENSE")).unwrap();
    let out = vendor(dir.path(), &["sync"]);
    // Stale means it tries to download, which fails offline or without credentials - either
    // way it must *not* claim to be up to date.
    assert!(
        !stdout(&out).contains("is up to date"),
        "unexpected stdout: {}",
        stdout(&out)
    );
}

#[test]
fn outdated_reports_dependencies_in_config_order() {
    // The download stage overlaps across dependencies; the commit stage must not.
    //
    // Locked and never installed, so each one is stale and none needs a version lookup.
    let dir = tempfile::tempdir().expect("temp dir");
    let names = ["zeta", "alpha", "middle", "beta"];
    let entries: Vec<String> = names
        .iter()
        .map(|name| {
            format!(
                r#"    "{name}": {{
      "version": "v1",
      "locked": true,
      "repository": "https://github.com/example/{name}",
      "files": ["one"]
    }}"#
            )
        })
        .collect();
    std::fs::write(
        dir.path().join("vendor.json"),
        format!(
            "{{\n  \"vendorDependencies\": {{\n{}\n  }}\n}}\n",
            entries.join(",\n")
        ),
    )
    .expect("writing config");

    let out = vendor(dir.path(), &["outdated"]);
    let expected = names.iter().fold(String::new(), |mut acc, name| {
        use std::fmt::Write as _;
        let _ = writeln!(acc, "{name} v1");
        acc
    });
    assert_eq!(stdout(&out), expected);
    assert_eq!(code(&out), 0);
}

#[test]
fn uninstall_removes_files_the_config_entry_and_the_lockfile() {
    let dir = up_to_date_project();
    let out = vendor(dir.path(), &["uninstall", "Coloris"]);
    assert_eq!(
        stdout(&out),
        "\u{1b}[32mSUCCESS: Uninstalled Coloris\u{1b}[0m\n"
    );
    assert_eq!(code(&out), 0);
    assert!(!dir.path().join("vendor/Coloris").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("vendor.json")).unwrap(),
        "{\n  \"vendorDependencies\": {}\n}\n"
    );
}

#[test]
fn uninstall_keep_drops_the_entries_and_leaves_the_files() {
    let dir = up_to_date_project();
    let before: Vec<_> = std::fs::read_dir(dir.path().join("vendor/Coloris"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != "vendor-lock.json")
        .collect();
    assert_ne!(before.len(), 0);

    let out = vendor(dir.path(), &["uninstall", "Coloris", "--keep"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        stdout(&out).contains("Removed Coloris from config and lockfile"),
        "{}",
        stdout(&out)
    );
    for name in before {
        assert!(
            dir.path().join("vendor/Coloris").join(&name).exists(),
            "{name:?}"
        );
    }
    assert!(!dir.path().join("vendor/Coloris/vendor-lock.json").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("vendor.json")).unwrap(),
        "{\n  \"vendorDependencies\": {}\n}\n"
    );
}

#[test]
fn uninstall_dry_run_lists_the_files_and_changes_nothing() {
    let dir = up_to_date_project();
    let config = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
    let folder = dir.path().join("vendor/Coloris");
    let files: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "vendor-lock.json")
        .collect();

    let out = vendor(dir.path(), &["uninstall", "Coloris", "--dry-run"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let printed = stdout(&out);
    assert!(printed.starts_with("Coloris"), "{printed}");
    assert!(printed.contains("deletes"), "{printed}");
    for name in &files {
        assert!(printed.contains(name.as_str()), "{name}: {printed}");
    }
    assert!(printed.contains("vendor.json\n"), "{printed}");
    assert!(printed.contains("vendor-lock.json\n"), "{printed}");
    assert!(
        printed.contains(&format!("vendor{}Coloris\n", std::path::MAIN_SEPARATOR)),
        "{printed}"
    );
    assert!(
        printed.contains("nothing was deleted or written"),
        "{printed}"
    );

    let out = vendor(dir.path(), &["rm", "Coloris", "--keep", "--dry-run"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let printed = stdout(&out);
    assert!(!printed.contains("deletes"), "{printed}");
    assert!(printed.contains("its files, and any program"), "{printed}");

    for name in &files {
        assert!(folder.join(name).exists(), "{name}");
    }
    assert!(folder.join("vendor-lock.json").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("vendor.json")).unwrap(),
        config
    );
}

#[test]
fn uninstall_leaves_the_destination_of_a_pattern_alone() {
    let dir = project(
        r#"{"vendorDependencies":{"tool":{"url":"https://x.io","version":"1","files":[{"{url}/t.zip":{"t/*.txt":"./","t/doc/":"doc/","t/a":"a"}}]}}}"#,
    );
    let folder = dir.path().join("vendor/tool");
    std::fs::create_dir_all(folder.join("doc")).unwrap();
    std::fs::write(folder.join("a"), "").unwrap();

    let out = vendor(dir.path(), &["uninstall", "tool", "--dry-run"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let printed = stdout(&out);
    assert!(printed.contains("deletes    \u{1b}[0ma\n"), "{printed}");
    assert!(!printed.contains("doc"), "{printed}");

    let out = vendor(dir.path(), &["uninstall", "tool"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(!folder.join("a").exists());
}

#[test]
fn uninstall_rewrites_a_shared_lockfile_without_a_trailing_newline() {
    let dir = project(
        r#"{
  "vendorConfig": {"vendorFolder": "./vendor"},
  "vendorDependencies": {
    "A": {"version": "v1", "repository": "https://github.com/a/b", "files": ["one"], "vendorFolder": "{vendorFolder}"},
    "B": {"version": "v1", "repository": "https://github.com/c/d", "files": ["two"], "vendorFolder": "{vendorFolder}"}
  }
}
"#,
    );
    let folder = dir.path().join("vendor");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("one"), "1").unwrap();
    std::fs::write(folder.join("two"), "2").unwrap();
    std::fs::write(
        folder.join("vendor-lock.json"),
        "{\n  \"A\": {\n    \"repository\": \"https://github.com/a/b\",\n    \"version\": \"v1\",\n    \"files\": {\n      \"one\": \"one\"\n    }\n  },\n  \"B\": {\n    \"repository\": \"https://github.com/c/d\",\n    \"version\": \"v1\",\n    \"files\": {\n      \"two\": \"two\"\n    }\n  }\n}\n",
    )
    .unwrap();

    let out = vendor(dir.path(), &["uninstall", "A"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(!folder.join("one").exists());
    assert!(folder.join("two").exists());
    assert_eq!(
        std::fs::read_to_string(folder.join("vendor-lock.json")).unwrap(),
        "{\n  \"B\": {\n    \"repository\": \"https://github.com/c/d\",\n    \"version\": \"v1\",\n    \"files\": {\n      \"two\": \"two\"\n    }\n  }\n}"
    );
}

#[test]
fn uninstalling_an_unknown_dependency_names_the_config_file() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor(dir.path(), &["uninstall", "Nope"]);
    assert!(
        stderr(&out).contains("ERROR: Dependency Nope not found in"),
        "unexpected stderr: {}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("vendor.json"));
    assert_eq!(code(&out), 1);
}

#[test]
fn several_names_are_all_checked_before_anything_changes() {
    let config =
        r#"{"vendorDependencies":{"tool":{"url":"https://x.io/t","version":"1","files":"t"}}}"#;
    for args in [
        vec!["update", "tool", "nope", "gone"],
        vec!["update", "tool", "nope", "gone", "--no-install"],
        vec!["uninstall", "tool", "nope", "gone"],
        vec!["uninstall", "tool", "nope", "gone", "--dry-run"],
    ] {
        let dir = project(config);
        let out = vendor(dir.path(), &args);
        assert_eq!(code(&out), 1, "{args:?}");
        assert!(
            stderr(&out).contains("Dependencies nope, gone not found in"),
            "{args:?}: {}",
            stderr(&out)
        );
        assert_eq!(stdout(&out), "", "{args:?} reported a partial run");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("vendor.json")).unwrap(),
            config,
            "{args:?} changed the config"
        );
    }
}

#[test]
fn uninstall_with_no_names_is_rejected() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor(dir.path(), &["uninstall"]);
    assert_eq!(stderr(&out), "error: missing required argument 'names'\n");
    assert_eq!(code(&out), 1);
}

#[test]
fn update_of_an_unknown_or_locked_dependency_is_rejected() {
    let dir = project(
        r#"{
  "vendorDependencies": {
    "Pinned": {
      "version": "v1",
      "repository": "https://github.com/a/b",
      "files": ["one"],
      "locked": true
    }
  }
}
"#,
    );
    let out = vendor(dir.path(), &["update", "Missing"]);
    assert!(
        stderr(&out).contains("ERROR: Dependency Missing not found in"),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&out), 1);

    let out = vendor(dir.path(), &["bump", "Pinned"]);
    assert_eq!(
        stderr(&out),
        "\u{1b}[31mERROR: Dependency Pinned is locked and cannot be upgraded\u{1b}[0m\n"
    );
    assert_eq!(code(&out), 1);
}

#[test]
fn install_without_files_is_rejected_before_any_request() {
    let dir = project(r#"{"vendorDependencies":{}}"#);
    let out = vendor(dir.path(), &["install", "https://github.com/a/b"]);
    assert_eq!(
        stderr(&out),
        "\u{1b}[31mERROR: you must provide files to install with -f or --files <files...>\u{1b}[0m\n"
    );
    assert_eq!(code(&out), 1);
}

#[test]
fn config_formats_are_all_discovered() {
    for (name, body) in [
        ("vendor.toml", "[vendorDependencies]\n"),
        ("vendor.yml", "vendorDependencies: {}\n"),
        ("vendor.yaml", "vendorDependencies: {}\n"),
        ("vendor.json", "{\"vendorDependencies\": {}}\n"),
        (
            "package.json",
            "{\"name\": \"x\", \"vendorDependencies\": {}}\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), body).unwrap();
        let out = vendor(dir.path(), &["sync"]);
        assert_eq!(stderr(&out), "", "stderr for {name}");
        assert_eq!(code(&out), 0, "exit code for {name}");
    }
}

#[test]
fn the_first_matching_config_name_wins() {
    let dir = tempfile::tempdir().unwrap();
    // vendor.toml outranks vendor.json; the invalid JSON must therefore never be parsed.
    std::fs::write(dir.path().join("vendor.toml"), "[vendorDependencies]\n").unwrap();
    std::fs::write(dir.path().join("vendor.json"), "not json at all").unwrap();
    let out = vendor(dir.path(), &["sync"]);
    assert_eq!(stderr(&out), "");
    assert_eq!(code(&out), 0);
}

/// A project in `vendor/` with one live dependency `A` and lock entries passed in as JSON.
///
/// `A` is locked and already installed, so `sync` and `outdated` both run offline.
fn project_with_lock(lock: &str, files: &[&str]) -> tempfile::TempDir {
    let dir = project(
        r#"{
  "vendorConfig": {"vendorFolder": "./vendor"},
  "vendorDependencies": {
    "A": {"version": "v1", "locked": true, "repository": "https://github.com/a/b", "files": ["one"], "vendorFolder": "{vendorFolder}"}
  }
}
"#,
    );
    let folder = dir.path().join("vendor");
    std::fs::create_dir_all(&folder).unwrap();
    for file in files {
        let path = folder.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }
    std::fs::write(folder.join("vendor-lock.json"), lock).unwrap();
    dir
}

const LIVE_ENTRY: &str =
    r#""A": {"repository": "https://github.com/a/b", "version": "v1", "files": {"one": "one"}}"#;

#[test]
fn sync_drops_lock_entries_the_config_no_longer_lists() {
    let dir = project_with_lock(
        &format!(
            r#"{{{LIVE_ENTRY}, "Gone": {{"repository": "https://github.com/c/d", "version": "v1", "files": {{"two": "nested/two"}}}}}}"#
        ),
        &["one", "nested/two"],
    );
    let folder = dir.path().join("vendor");

    let out = vendor(dir.path(), &["sync"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(folder.join("one").exists());
    assert!(
        folder.join("nested/two").exists(),
        "deleting files is left to `uninstall`"
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("vendor-lock.json")).unwrap(),
        "{\n  \"A\": {\n    \"repository\": \"https://github.com/a/b\",\n    \"version\": \"v1\",\n    \"files\": {\n      \"one\": \"one\"\n    }\n  }\n}\n"
    );
}

#[test]
fn outdated_leaves_stale_lock_entries_alone() {
    let lock = format!(
        r#"{{{LIVE_ENTRY}, "Gone": {{"repository": "https://github.com/c/d", "version": "v1", "files": {{"two": "two"}}}}}}"#
    );
    let dir = project_with_lock(&lock, &["one", "two"]);
    let folder = dir.path().join("vendor");

    let out = vendor(dir.path(), &["outdated"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(folder.join("two").exists());
    assert_eq!(
        std::fs::read_to_string(folder.join("vendor-lock.json")).unwrap(),
        lock
    );
}

// ---------------------------------------------------------------------------------------
// Installers
// ---------------------------------------------------------------------------------------

/// A config whose one dependency runs an installer from an address nothing listens on, so a run
/// that gets past the gate fails at the download and nothing is ever executed.
const INSTALLER_CONFIG: &str = r#"{"vendorDependencies":{"tool":{
    "url":"http://127.0.0.1:9/setup.exe","version":"1",
    "files":{"{url}":"setup.exe"},"install":"installer"
}}}"#;

const REFUSED: &str = "runs installers for: tool";

#[test]
fn a_project_config_found_by_searching_may_not_run_installers() {
    let dir = project(INSTALLER_CONFIG);
    let out = vendor(dir.path(), &["sync"]);
    assert!(stderr(&out).contains(REFUSED), "{}", stderr(&out));
    assert!(stderr(&out).contains("--trust"));
    assert_eq!(code(&out), 1);
    assert!(!dir.path().join("vendor").exists());
}

#[test]
fn trust_or_the_users_own_config_passes_the_gate() {
    let dir = project(INSTALLER_CONFIG);
    let allowed = vendor(dir.path(), &["sync", "--trust"]);
    let named = vendor(dir.path(), &["-c", ".", "sync"]);
    let elsewhere = tempfile::tempdir().unwrap();
    let fallback = vendor_with_default_config(elsewhere.path(), dir.path(), &["sync"]);
    let pointed = command(elsewhere.path(), &["sync"])
        .env("VENDOR_CONFIG", dir.path())
        .output()
        .expect("running the vendor binary");
    for out in [allowed, named, fallback, pointed] {
        // Past the gate, the download to a closed port is what fails.
        assert!(!stderr(&out).contains(REFUSED), "{}", stderr(&out));
        assert_eq!(code(&out), 1);
    }
}

#[test]
fn an_installer_entry_must_name_exactly_one_file() {
    let dir = project(
        r#"{"vendorDependencies":{"tool":{
            "url":"http://127.0.0.1:9","version":"1",
            "files":{"{url}/a.exe":"a.exe","{url}/b.exe":"b.exe"},"install":"installer"
        }}}"#,
    );
    let out = vendor(dir.path(), &["sync"]);
    assert!(
        stderr(&out).contains("must name exactly one file to run (they name 2)"),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&out), 1);
}

// ---------------------------------------------------------------------------------------
// Writing and deleting outside the project
// ---------------------------------------------------------------------------------------

const OUTSIDE: &str = "writes outside its folder";

/// A `project` folder inside a temporary root, with `config` as its `vendor.json`.
fn nested_project(config: &serde_json::Value) -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("vendor.json"), config.to_string()).unwrap();
    (root, project)
}

#[test]
fn a_project_config_may_not_write_outside_its_folder() {
    let base = serve_text("payload");
    let tool = |extra: serde_json::Value| {
        let mut tool = serde_json::json!({ "url": format!("{base}/f.txt"), "version": "1" });
        tool.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::json!({ "vendorDependencies": { "tool": tool } })
    };
    for (config, written) in [
        (
            tool(serde_json::json!({ "files": [{ "{url}": "../../../escape.txt" }] })),
            "escape.txt",
        ),
        (
            tool(
                serde_json::json!({ "files": [{ "{url}": "f.txt" }], "vendorFolder": "../elsewhere" }),
            ),
            "elsewhere/f.txt",
        ),
    ] {
        let (root, project) = nested_project(&config);
        let refused = vendor(&project, &["sync"]);
        assert!(stderr(&refused).contains(OUTSIDE), "{}", stderr(&refused));
        assert!(stderr(&refused).contains("--trust"));
        assert_eq!(code(&refused), 1);
        assert!(!root.path().join(written).exists());

        for args in [&["sync", "--trust"][..], &["-c", ".", "sync"]] {
            let allowed = vendor(&project, args);
            assert_eq!(code(&allowed), 0, "{args:?}: {}", stderr(&allowed));
            assert!(root.path().join(written).exists(), "{args:?}");
            std::fs::remove_file(root.path().join(written)).unwrap();
        }
    }
}

/// Records, as a yes at the prompt would, that the user trusts `project`'s `tool` to write
/// `outside`.
fn record_trust(project: &Path, outside: &[&str]) {
    let config = resolved_config(project);
    let config = Path::new(config.trim_end());
    let root = config.parent().unwrap().parent().unwrap();
    let need = vendorfiles_core::trust::Need {
        name: "tool".to_owned(),
        outside: outside.iter().map(|path| root.join(path)).collect(),
        installer: None,
    };
    let key = vendorfiles_core::ownership::ownership_key(config, "tool");
    let owned = state_dir().join("owned");
    std::fs::create_dir_all(&owned).unwrap();
    let record = serde_json::json!({ "trusted": need.hash() });
    std::fs::write(owned.join(format!("{key}.json")), record.to_string()).unwrap();
}

#[test]
fn a_recorded_trust_lets_the_config_write_what_it_covers_and_no_more() {
    let base = serve_text("payload");
    let files = |outputs: &[&str]| {
        let files: Vec<_> = outputs
            .iter()
            .map(|output| serde_json::json!({ format!("{base}/{output}"): format!("../../../{output}") }))
            .collect();
        serde_json::json!({ "vendorDependencies": { "tool": {
            "url": format!("{base}/f.txt"), "version": "1", "files": files,
        }}})
    };
    let (root, project) = nested_project(&files(&["a.txt"]));
    record_trust(&project, &["a.txt"]);
    let trusted = vendor(&project, &["sync"]);
    assert_eq!(code(&trusted), 0, "{}", stderr(&trusted));
    assert!(root.path().join("a.txt").exists());

    // A pull that adds an outside path asks again.
    std::fs::write(
        project.join("vendor.json"),
        files(&["a.txt", "b.txt"]).to_string(),
    )
    .unwrap();
    let changed = vendor(&project, &["sync"]);
    assert!(stderr(&changed).contains(OUTSIDE), "{}", stderr(&changed));
    assert!(stderr(&changed).contains("b.txt"));
    assert!(stderr(&changed).contains("--trust"));
    assert_eq!(code(&changed), 1);
    assert!(!root.path().join("b.txt").exists());
}

#[test]
fn dry_run_lists_what_needs_trust_and_asks_nothing() {
    let base = serve_text("payload");
    let config = serde_json::json!({ "vendorDependencies": { "tool": {
        "url": format!("{base}/f.txt"), "version": "1", "files": [{ "{url}": "../../../escape.txt" }],
    }}});
    let (root, project) = nested_project(&config);
    let out = vendor(&project, &["sync", "--dry-run", "--offline"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let printed = stdout(&out);
    assert!(printed.contains("escape.txt"), "{printed}");
    assert!(printed.contains("until you trust this config"), "{printed}");
    assert!(!root.path().join("escape.txt").exists());
}

#[test]
fn a_lockfile_never_authorises_a_delete_outside_the_folder_it_describes() {
    let base = serve_text("payload");
    let config = serde_json::json!({ "vendorDependencies": { "tool": {
        "url": format!("{base}/f.txt"), "version": "2", "files": [{ "{url}": "f.txt" }],
    }}});
    for args in [&["sync"][..], &["-c", ".", "sync"], &["uninstall", "tool"]] {
        let (root, project) = nested_project(&config);
        let victim = root.path().join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        let folder = project.join("vendor/tool");
        std::fs::create_dir_all(&folder).unwrap();
        let lock = serde_json::json!({ "tool": {
            "url": format!("{base}/f.txt"), "version": "1",
            "files": { "x": "../../../victim.txt" },
        }});
        std::fs::write(folder.join("vendor-lock.json"), lock.to_string()).unwrap();

        let out = vendor(&project, args);
        assert_eq!(code(&out), 0, "{args:?}: {}", stderr(&out));
        assert!(victim.exists(), "{args:?}");
    }
}

#[test]
fn a_project_lockfile_cannot_move_its_deletes_with_save_path() {
    let base = serve_text("payload");
    let config = serde_json::json!({
        "vendorConfig": { "singleLockfile": true },
        "vendorDependencies": { "tool": {
            "url": format!("{base}/f.txt"), "version": "2", "files": [{ "{url}": "f.txt" }],
        }},
    });
    let (root, project) = nested_project(&config);
    let victim = root.path().join("home/f.txt");
    std::fs::create_dir_all(victim.parent().unwrap()).unwrap();
    std::fs::write(&victim, "keep").unwrap();
    let lock = serde_json::json!({ "tool": {
        "url": format!("{base}/f.txt"), "version": "1",
        "files": { "{url}": "f.txt" }, "savePath": "../home",
    }});
    std::fs::write(project.join("vendor-lock.json"), lock.to_string()).unwrap();

    let out = vendor(&project, &["sync"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(victim.exists());
    assert!(project.join("vendor/tool/f.txt").exists());
}

// ---------------------------------------------------------------------------------------
// JSON output and config-only updates
// ---------------------------------------------------------------------------------------

/// Answers every request with `body` until the test process ends, and returns the base URL.
fn serve_text(body: &'static str) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().expect("a bound address").port();
    std::thread::spawn(move || {
        for mut socket in listener.incoming().flatten() {
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes());
            let _ = socket.write_all(body.as_bytes());
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// A project whose `tool` is at version 1 while the page it checks says 2.
fn project_behind() -> (tempfile::TempDir, String) {
    let base = serve_text("2");
    let config = serde_json::json!({
        "vendorDependencies": {
            "tool": {
                "version": "1",
                "url": format!("{base}/{{version}}/f.txt"),
                "latest": format!("{base}/latest"),
                "files": [{ "{url}": "f.txt" }],
            }
        }
    });
    (project(&config.to_string()), base)
}

#[test]
fn outdated_json_lists_the_newer_version() {
    let (dir, base) = project_behind();
    let out = vendor(dir.path(), &["outdated", "--json"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(
        report,
        serde_json::json!({ "changes": [{
            "name": "tool",
            "source": format!("{base}/{{version}}/f.txt"),
            "from": "1",
            "to": "2",
            "releaseUrl": null,
            "publishedAt": null,
        }] })
    );
}

#[test]
fn outdated_reports_config_drift_even_when_the_install_is_current() {
    let (dir, _) = project_behind();
    let config = dir.path().join("vendor.json");
    let before = std::fs::read(&config).unwrap();
    let updated = vendor(dir.path(), &["update"]);
    assert_eq!(code(&updated), 0, "{}", stderr(&updated));
    std::fs::write(config, before).unwrap();
    let out = vendor(dir.path(), &["outdated", "--json"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["changes"][0]["from"], "1");
    assert_eq!(report["changes"][0]["to"], "2");
}

#[test]
fn outdated_json_prints_an_empty_list_when_nothing_is_newer() {
    let dir = project_with_lock(&format!("{{{LIVE_ENTRY}}}"), &["one"]);
    let out = vendor(dir.path(), &["outdated", "--json"]);
    assert_eq!(stdout(&out), "{\n  \"changes\": []\n}\n");
    assert_eq!(code(&out), 0);
}

#[test]
fn update_no_install_writes_the_config_and_downloads_nothing() {
    let (dir, _base) = project_behind();
    let out = vendor(dir.path(), &["update", "--no-install", "--json"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(report["changes"][0]["from"], "1");
    assert_eq!(report["changes"][0]["to"], "2");
    assert!(report.get("error").is_none(), "{report}");

    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("vendor.json")).unwrap())
            .unwrap();
    assert_eq!(config["vendorDependencies"]["tool"]["version"], "2");
    assert!(!dir.path().join("vendor").exists());
}

#[test]
fn a_no_install_dry_run_shows_only_the_version_changes() {
    let (dir, _base) = project_behind();
    let before = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
    let out = vendor(dir.path(), &["update", "--no-install", "--dry-run"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let printed = stdout(&out);
    assert!(
        printed.contains("tool \u{1b}[31m1\u{1b}[0m -> \u{1b}[32m2\u{1b}[0m"),
        "{printed}"
    );
    assert!(!printed.contains("  download"), "{printed}");
    assert!(
        printed.contains("nothing was downloaded or written"),
        "{printed}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("vendor.json")).unwrap(),
        before
    );
}

#[test]
fn json_refuses_dry_run_and_pr() {
    let dir = project("{}");
    for (args, message) in [
        (
            vec!["update", "--json", "--dry-run"],
            "can't be combined with --dry-run",
        ),
        (vec!["update", "--json", "--pr"], "use one of them"),
    ] {
        let out = vendor(dir.path(), &args);
        assert!(stderr(&out).contains(message), "{args:?}: {}", stderr(&out));
        assert_eq!(code(&out), 1, "{args:?}");
    }
}

/// A project whose `tool` updates cleanly and whose `bad` fails to download, after `tool` in
/// config order.
fn project_half_broken() -> tempfile::TempDir {
    let base = serve_text("2");
    let config = serde_json::json!({
        "vendorDependencies": {
            "tool": {
                "version": "1",
                "url": format!("{base}/{{version}}/f.txt"),
                "latest": format!("{base}/latest"),
                "files": [{ "{url}": "f.txt" }],
            },
            "bad": {
                "version": "1",
                "url": "http://127.0.0.1:9/{version}/g.txt",
                "latest": format!("{base}/latest"),
                "files": [{ "{url}": "g.txt" }],
            }
        }
    });
    project(&config.to_string())
}

#[test]
fn json_reports_the_changes_made_before_a_failure() {
    let dir = project_half_broken();
    let out = vendor(dir.path(), &["update", "--json"]);
    assert_eq!(code(&out), 1);
    let report: serde_json::Value =
        serde_json::from_str(&stdout(&out)).unwrap_or_else(|e| panic!("{e}: {}", stdout(&out)));
    let names: Vec<&str> = report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["tool"], "{report}");
    assert!(report["error"].is_string(), "{report}");
    assert!(stderr(&out).contains("ERROR:"), "{}", stderr(&out));
}

#[test]
fn update_json_installs_and_reports_the_change() {
    let (dir, _base) = project_behind();
    let out = vendor(dir.path(), &["update", "--json"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(report["changes"][0]["to"], "2", "{report}");
    assert!(dir.path().join("vendor/tool/f.txt").exists());
}

#[test]
fn update_named_json_reports_only_that_dependency() {
    let (dir, _base) = project_behind();
    let out = vendor(dir.path(), &["update", "tool", "--no-install", "--json"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(report["changes"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(report["changes"][0]["name"], "tool");
}

#[test]
fn pr_describes_the_bumps_made_before_a_failure() {
    let dir = project_half_broken();
    let out = vendor(dir.path(), &["update", "--pr"]);
    assert_eq!(code(&out), 1);
    let body = stdout(&out);
    // No trailing newline: the body is handed to the workflow as is.
    assert!(
        body.starts_with("* Bump [tool](") && body.ends_with("from ❌ 1 to ✅ 2"),
        "{body:?}"
    );
    assert!(!body.contains("bad"), "{body}");
}

#[test]
fn pr_prints_the_body_alone() {
    let (dir, _base) = project_behind();
    let out = vendor(dir.path(), &["update", "--no-install", "--pr"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let body = stdout(&out);
    assert!(body.starts_with("* Bump [tool]("), "{body:?}");
    assert!(body.ends_with("from ❌ 1 to ✅ 2"), "{body:?}");
}

#[test]
fn pr_with_names_describes_only_those_dependencies() {
    let (dir, _base) = project_behind();
    let out = vendor(dir.path(), &["update", "tool", "--no-install", "--pr"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let body = stdout(&out);
    assert!(body.starts_with("* Bump [tool]("), "{body:?}");
    assert!(body.ends_with("from ❌ 1 to ✅ 2"), "{body:?}");
}

#[test]
fn explicit_trust_records_only_the_reviewed_paths() {
    let dir = project(
        r#"{"vendorDependencies":{"tool":{"url":"https://example.com/tool","version":"1","files":"tool","vendorFolder":"../outside"}}}"#,
    );
    let preview = vendor(dir.path(), &["trust", "--dry-run"]);
    assert_eq!(code(&preview), 0, "{}", stderr(&preview));
    assert!(stderr(&preview).contains("outside"));
    let approved = vendor(dir.path(), &["trust"]);
    assert!(
        stdout(&approved).contains("Remembered approvals"),
        "{}",
        stderr(&approved)
    );
    let again = vendor(dir.path(), &["trust", "--dry-run"]);
    assert!(stdout(&again).contains("No new approvals"));
    let path = dir.path().join("vendor.json");
    std::fs::write(
        &path,
        std::fs::read_to_string(&path)
            .unwrap()
            .replace("../outside", "../changed"),
    )
    .unwrap();
    let changed = vendor(dir.path(), &["trust", "--dry-run"]);
    assert!(stderr(&changed).contains("changed"));
    assert!(!dir.path().join("vendor-lock.json").exists());
}
