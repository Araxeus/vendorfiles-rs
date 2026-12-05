//! Command dispatch - the layer between parsed arguments and the library's operations.

mod completions;
mod config;
mod init;
mod install;
mod login;
mod report;
mod search;
mod trust;

use anyhow::{Result, bail};
use vendorfiles_core::error::VendorError;
use vendorfiles_core::progress::Reporter;
use vendorfiles_core::{
    GitHubClient, InstallOptions, InstallPlan, Mode, Output, Session, SyncOptions, Workspace, auth,
};

use crate::cli::{Cli, Command, ConfigCommand};
use completions::completions;
use config::{edit_config, list_dependencies};
use install::{Preview, install_all};
use search::search;
use trust::trusting;

/// Answers the commands that need no config file, or only its path.
///
/// `Some` means the command was dealt with here; `None` hands it on to the workspace path.
async fn dispatch_without_workspace(cli: &Cli) -> Option<Result<()>> {
    Some(match &cli.command {
        // A completion script has nothing to do with a project, so asking for one outside a
        // project should not fail.
        Command::Completions { shell } => completions(shell).await,

        // A config is what `init` makes, so it never looks for one first.
        Command::Init {
            target,
            folder,
            yes,
        } => match (target, &cli.config) {
            (Some(_), Some(_)) => Err(anyhow::anyhow!(
                "name the config once, either as an argument or with -c"
            )),
            (given, config) => {
                let ask = !yes && init::can_ask(cli.plain);
                init::init(
                    given.as_deref().or(config.as_deref()),
                    folder.as_deref(),
                    ask,
                )
                .await
            }
        },

        // A config that no longer loads is exactly when its path is worth asking for, and
        // `config edit` is how it gets repaired - so neither of these parses the file.
        Command::Config { command: None } => match Workspace::locate(cli.config.as_deref()).await {
            Ok(path) => {
                println!("{}", path.display());
                Ok(())
            }
            Err(error) => Err(explain(error, cli.config.as_deref()).await),
        },
        Command::Config {
            command: Some(ConfigCommand::Edit { editor }),
        } => match Workspace::locate(cli.config.as_deref()).await {
            Ok(path) => edit_config(&path, editor.as_deref()),
            Err(error) => Err(explain(error, cli.config.as_deref()).await),
        },

        // Authenticating is not a project-scoped action; the reference's blanket `preAction`
        // hook made `vendor login` fail outside a project.
        // No GitHub token is the word `status`, so `vendor auth status` cannot shadow a login.
        Command::Login { token } => match token.as_deref() {
            Some("status") => auth::status().await.map_err(Into::into),
            Some(token) => auth::login_with_token(token).await.map_err(Into::into),
            // The device flow needs someone to read a code and open a browser, so without a
            // terminal it would only poll until the code expired.
            None if !init::can_ask(false) => Err(anyhow::anyhow!(
                "vendor login needs a terminal to log in through the browser. Pass a token: vendor login <token>, or set GITHUB_TOKEN"
            )),
            None => login::device_flow().await,
        },
        Command::Logout => auth::logout().await.map_err(Into::into),

        // The registry is not the project's, so finding a program to add needs no config.
        Command::Search { terms, refresh } => search(&terms.join(" "), *refresh).await,
        Command::Install {
            list: true,
            sources,
            refresh,
            ..
        } => search(&sources.join(" "), *refresh).await,

        _ => return None,
    })
}

/// Loads the workspace and runs the requested command.
pub async fn dispatch(cli: Cli) -> Result<()> {
    let flags = cli.command.flags();
    if let Some(complaint) = cli.command.misuse() {
        bail!(complaint);
    }
    if let Some(result) = dispatch_without_workspace(&cli).await {
        return result;
    }

    let output = if flags.json {
        Output::Json
    } else if flags.pr {
        Output::Pr
    } else {
        Output::Human
    };
    // Set before the session builds its display: `--pr` and `--json` mean stdout is a
    // machine-readable summary, so nothing should animate.
    vendorfiles_core::ui::set_quiet(output != Output::Human);
    trust::allow_asking(cli.plain, output != Output::Human);

    let config_location = cli.config;
    let workspace = match Workspace::load(config_location.as_deref()).await {
        Ok(workspace) => workspace,
        Err(error)
            if offers_config(&cli.command, &error, config_location.as_deref(), cli.plain) =>
        {
            if !init::offer(config_location.as_deref()).await? {
                return Err(explain(error, config_location.as_deref()).await);
            }
            Workspace::load(config_location.as_deref()).await?
        }
        Err(error) => return Err(explain(error, config_location.as_deref()).await),
    };
    if matches!(cli.command, Command::Install { .. }) {
        warn_about_package_json(&workspace, config_location.as_deref()).await;
    }

    // Listing reads the file and nothing else, so it stops here rather than paying for a
    // credential lookup and a display it would never draw on.
    if matches!(
        cli.command,
        Command::List
            | Command::Config {
                command: Some(ConfigCommand::List)
            }
    ) {
        list_dependencies(&workspace);
        return Ok(());
    }

    let github = GitHubClient::new(auth::resolve_token_async().await)?;
    // `--plain` asks for the output a pipe would get: no region, just the lines.
    let mut session = if cli.plain {
        Session::with_reporter(github, workspace, Reporter::new(false))
    } else {
        Session::new(github, workspace)
    };
    session.trust |= flags.trust;
    session.output = output;

    if !flags.dry_run
        && matches!(
            cli.command,
            Command::Install { .. }
                | Command::Sync { .. }
                | Command::Update { .. }
                | Command::Uninstall { .. }
        )
    {
        session.begin_mutation().await?;
    }
    let outcome = run_command(&mut session, cli.command).await;
    // Printed on failure too: the changes made before it are already in the config.
    match session.output {
        Output::Json => {
            let mut report = serde_json::json!({ "changes": session.changes });
            if let Err(error) = &outcome {
                report["error"] = error.to_string().into();
            }
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Output::Pr => report::print_pull_request_body(&session.changes),
        Output::Human => {}
    }

    let already_said = outcome
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<VendorError>())
        .is_some_and(|error| matches!(error, VendorError::RateLimited(_)));
    if !already_said {
        session.github.report_quota().await;
    }
    outcome
}

/// Whether a failed load is one `install` can recover from by creating the config: none was
/// found, or `-c` names one that does not exist yet. Only a person at the terminal is asked, and
/// `--dry-run` promises to write nothing.
fn offers_config(
    command: &Command,
    error: &VendorError,
    config: Option<&str>,
    plain: bool,
) -> bool {
    let missing = match error {
        VendorError::NoConfigFile => true,
        VendorError::ReadFile { .. } => config.is_some(),
        _ => false,
    };
    missing && matches!(command, Command::Install { dry_run: false, .. }) && init::can_ask(plain)
}

/// Warns when `install` passed over a `package.json` without vendor keys and fell back to the
/// `DEFAULT_VENDOR_CONFIG` config, since the user likely expected the project's own.
async fn warn_about_package_json(workspace: &Workspace, config: Option<&str>) {
    let start = vendorfiles_core::config::search_start(config);
    let Some(package_json) = vendorfiles_core::config::unclaimed_package_json(&start).await else {
        return;
    };
    let config_path = &workspace.file.settings.path;
    if config_path.parent() == package_json.parent() {
        return;
    }
    vendorfiles_core::ui::warning(format!(
        "package.json has no vendor keys, so this installs into {}. Run vendor init to give this folder its own config.",
        config_path.display()
    ));
}

/// Adds the way out to a missing-config error.
async fn explain(error: VendorError, config: Option<&str>) -> anyhow::Error {
    if !matches!(error, VendorError::NoConfigFile) {
        return error.into();
    }
    let start = vendorfiles_core::config::search_start(config);
    if vendorfiles_core::config::unclaimed_package_json(&start)
        .await
        .is_some()
    {
        anyhow::anyhow!(
            "{error} Run vendor init to create one, or vendor init package.json to use package.json."
        )
    } else {
        anyhow::anyhow!("{error} Run vendor init to create one.")
    }
}

async fn run_command(session: &mut Session, command: Command) -> Result<()> {
    match command {
        Command::Trust { dry_run } => trust::remember(session, dry_run).await?,
        Command::Sync {
            names,
            force,
            dry_run,
            offline,
            ..
        } => sync(session, names, force, dry_run, offline).await?,

        Command::Update {
            names,
            no_install,
            dry_run,
            offline,
            ..
        } => {
            let options = SyncOptions {
                should_update: true,
                force: false,
                only: Vec::new(),
                mode: if no_install {
                    Mode::ConfigOnly
                } else {
                    Mode::Install
                },
            };
            if names.is_empty() {
                if dry_run {
                    report_all(session, &options, offline, no_install).await?;
                } else {
                    trusting!(session.sync(options.clone()).await)?;
                }
            } else {
                // Every name is checked before the first one changes anything.
                let dependencies = upgradables(session, names)?;
                if dry_run {
                    report_named(session, dependencies, offline, no_install).await?;
                } else {
                    for dependency in dependencies {
                        upgrade_one(session, dependency, options.mode).await?;
                    }
                }
            }
        }

        Command::Outdated { .. } => {
            session
                .sync(SyncOptions {
                    should_update: true,
                    mode: Mode::Outdated,
                    ..SyncOptions::default()
                })
                .await?;
        }

        Command::Install {
            sources,
            name,
            files,
            refresh,
            dry_run,
            offline,
            ..
        } => {
            install_all(
                session,
                &sources,
                name.flatten(),
                files,
                Preview {
                    refresh,
                    dry_run,
                    offline,
                },
            )
            .await?;
        }

        Command::Uninstall {
            names,
            keep,
            dry_run,
        } => uninstall_all(session, names, keep, dry_run).await?,

        // Handled above, either before or straight after the config is read.
        Command::List | Command::Config { .. } => {
            unreachable!("config and list are dispatched without a session")
        }
        Command::Login { .. } | Command::Logout => {
            unreachable!("login and logout are dispatched without a workspace")
        }
        Command::Completions { .. } | Command::Search { .. } | Command::Init { .. } => {
            unreachable!("completions, search and init are dispatched without a workspace")
        }
    }

    Ok(())
}

/// The config key `typed` names through an alias, or `typed` itself.
fn config_name(session: &Session, typed: String) -> String {
    session
        .workspace
        .dependency_name(&typed)
        .map_or(typed, str::to_owned)
}

/// The config keys `typed` names, once every one of them is known to name a dependency.
///
/// Fails before anything changes, listing every name the config doesn't have.
fn known_names(session: &Session, typed: Vec<String>) -> Result<Vec<String>> {
    let names: Vec<String> = typed
        .into_iter()
        .map(|name| config_name(session, name))
        .collect();
    let unknown: Vec<&str> = names
        .iter()
        .filter(|name| !session.workspace.dependencies.contains_key(*name))
        .map(String::as_str)
        .collect();
    let path = session.workspace.file.display_path();
    match unknown.as_slice() {
        [] => Ok(names),
        [name] => Err(VendorError::DependencyNotFound {
            name: (*name).to_owned(),
            path,
        }
        .into()),
        many => bail!("Dependencies {} not found in {path}", many.join(", ")),
    }
}

/// `uninstall`, or with `dry_run` what it would do.
async fn uninstall_all(
    session: &mut Session,
    names: Vec<String>,
    keep: bool,
    dry_run: bool,
) -> Result<()> {
    // `name:variant` removes one variant of a registry program. Every name is checked before the
    // first one changes anything.
    let (variants, whole): (Vec<String>, Vec<String>) =
        names.into_iter().partition(|name| name.contains(':'));
    let mut removals: Vec<Removal> = known_names(session, whole)?
        .into_iter()
        .map(Removal::Whole)
        .collect();
    for name in variants {
        removals.push(variant_removal(session, &name, keep).await?);
    }
    for removal in removals {
        match removal {
            Removal::Whole(name) if dry_run => {
                report::print_uninstall(&session.plan_uninstall(&name, keep).await?);
            }
            Removal::Whole(name) => session.uninstall(&name, keep).await?,
            Removal::Variant { name, entry, .. } if dry_run => {
                let plan = session
                    .plan_install(entry.resolve(&name)?, &InstallOptions::default(), true)
                    .await?;
                report::print_variant_removal(&plan);
                report::print_config_note(
                    std::slice::from_ref(&plan),
                    &session.workspace.file.display_path(),
                );
            }
            Removal::Variant { name, entry, value } => {
                // The files changed, so the install clears the old ones, unloading any fonts,
                // and puts the rest back at the recorded version. The config changes once that
                // has worked.
                let dependency = entry.resolve(&name)?;
                trusting!(
                    Box::pin(session.install(dependency.clone(), InstallOptions::default())).await
                )?;
                session
                    .workspace
                    .file
                    .document
                    .set_dependency_value(&name, "files", &value)?;
                session.workspace.file.write().await?;
            }
        }
    }
    if dry_run {
        report::print_nothing_changed();
    }
    Ok(())
}

/// What `uninstall` takes out for one name.
enum Removal {
    /// The whole entry.
    Whole(String),
    /// One variant of the entry `name`, which keeps `entry`'s files. `value` is the config
    /// value for them.
    Variant {
        name: String,
        entry: Box<vendorfiles_core::model::RawDependency>,
        value: serde_json::Value,
    },
}

/// Finds the entry holding the variant `typed` names. The last variant takes the whole entry.
async fn variant_removal(session: &mut Session, typed: &str, keep: bool) -> Result<Removal> {
    let registry = vendorfiles_core::registry::load(false).await?;
    let program = typed.split(':').next().unwrap_or(typed);
    let Some(listed) = registry.entry(typed)? else {
        bail!("'{program}' is not in the program registry");
    };
    // The entry may have been renamed with `-n`, so it is found by its repository too.
    let name = if session.workspace.dependencies.contains_key(&listed.name) {
        listed.name.clone()
    } else {
        listed
            .repository
            .as_deref()
            .and_then(|repository| install::variant_home(&session.workspace, repository))
            .unwrap_or_else(|| listed.name.clone())
    };
    let entry = session
        .workspace
        .dependencies
        .get(&name)
        .cloned()
        .ok_or_else(|| VendorError::DependencyNotFound {
            name: name.clone(),
            path: session.workspace.file.display_path(),
        })?;
    let held = entry.files.clone().unwrap_or_default();
    let files: Vec<_> = held
        .iter()
        .filter(|file| !listed.files.contains(file))
        .cloned()
        .collect();
    if files.len() == held.len() {
        bail!("'{name}' holds no '{typed}'");
    }
    if files.is_empty() {
        return Ok(Removal::Whole(name));
    }
    if keep {
        bail!(
            "--keep leaves a whole entry's files in place, so it can't take one variant out of '{name}'"
        );
    }
    let value = vendorfiles_core::model::files_config_value(&files, entry.url.as_deref());
    let mut entry = entry;
    entry.files = Some(files);
    session
        .workspace
        .dependencies
        .insert(name.clone(), entry.clone());
    Ok(Removal::Variant {
        name,
        entry: Box::new(entry),
        value,
    })
}

/// `sync --dry-run` and `update --dry-run` for the whole config.
async fn report_all(
    session: &Session,
    options: &SyncOptions,
    offline: bool,
    no_install: bool,
) -> Result<()> {
    let plans = session.plan_all(options, offline).await?;
    if plans.is_empty() {
        vendorfiles_core::ui::info(session.workspace.no_dependencies_notice());
        return Ok(());
    }
    finish_report(
        session,
        &plans,
        offline && options.should_update,
        no_install,
    );
    Ok(())
}

/// Prints the plans of a dry run and its footer. `no_install` shows only the version changes.
fn finish_report(session: &Session, plans: &[InstallPlan], offline_update: bool, no_install: bool) {
    if no_install {
        report::print_versions(plans);
    } else {
        report::print_all(plans);
    }
    report::print_config_note(plans, &session.workspace.file.display_path());
    report::print_offline_update_note(offline_update);
    report::print_nothing_written();
}

/// `sync`, or `sync <names>`, or with `dry_run` what it would do.
async fn sync(
    session: &mut Session,
    names: Vec<String>,
    force: bool,
    dry_run: bool,
    offline: bool,
) -> Result<()> {
    // Every name is checked before the first one changes anything.
    let options = SyncOptions {
        force,
        only: known_names(session, names)?,
        ..SyncOptions::default()
    };
    if dry_run {
        report_all(session, &options, offline, false).await
    } else {
        Ok(trusting!(session.sync(options.clone()).await)?)
    }
}

/// `update <names> --dry-run`.
async fn report_named(
    session: &Session,
    dependencies: Vec<vendorfiles_core::Dependency>,
    offline: bool,
    no_install: bool,
) -> Result<()> {
    let mut options = InstallOptions::default();
    options.should_update = true;
    let mut plans = Vec::with_capacity(dependencies.len());
    for dependency in dependencies {
        plans.push(Box::pin(session.plan_install(dependency, &options, offline)).await?);
    }
    finish_report(session, &plans, offline, no_install);
    Ok(())
}

/// `vendor update <name>` - re-resolve one dependency to its latest version.
async fn upgrade_one(
    session: &mut Session,
    dependency: vendorfiles_core::Dependency,
    mode: Mode,
) -> Result<()> {
    let mut options = InstallOptions::default();
    options.should_update = true;
    options.mode = mode;
    trusting!(session.install(dependency.clone(), options.clone()).await)?;
    Ok(())
}

/// The dependencies `update <names>` would move, once every one is known to be one that can.
fn upgradables(session: &Session, names: Vec<String>) -> Result<Vec<vendorfiles_core::Dependency>> {
    known_names(session, names)?
        .iter()
        .map(|name| upgradable(session, name))
        .collect()
}

/// The dependency `update <name>` would move, once it is known to be one that can move.
fn upgradable(session: &Session, name: &str) -> Result<vendorfiles_core::Dependency> {
    let entry = session.workspace.dependencies[name].clone();

    if entry.repository.is_none() && !entry.is_url() {
        bail!(VendorError::NoRepositoryForDependency(name.to_owned()));
    }
    if entry.files.as_ref().is_none_or(Vec::is_empty) {
        bail!(VendorError::NoFilesForDependency(name.to_owned()));
    }
    if entry.locked == Some(true) {
        bail!(VendorError::DependencyLocked(name.to_owned()));
    }

    // A `url` entry is checked up front: its files are URLs, and a bad one would otherwise
    // surface as a failed request.
    if entry.is_url() {
        return Ok(entry.validate_and_resolve(name)?);
    }
    Ok(entry.resolve(name)?)
}
