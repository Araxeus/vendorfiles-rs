//! `vendor install` - resolve sources and add them to the config.

use anyhow::{Result, bail};
use vendorfiles_core::config::ConfigDocument;
use vendorfiles_core::error::VendorError;
use vendorfiles_core::model::{Aliases, DefaultOptions, HashVersionFile, RawDependency};
use vendorfiles_core::template::{
    is_github_url, is_owner_repo_shorthand, owner_and_name_from_repo_url,
};
use vendorfiles_core::{ConfigFormat, FileEntry, InstallOptions, Session, Workspace, registry, ui};

use crate::error::CliError;
use crate::{known, source};

/// What a `source` argument turned out to name.
struct Source {
    /// The repository's URL, or `None` for a registry program that downloads from a `url`.
    repository: Option<String>,
    /// A name this tool knows describes itself.
    known: Option<known::Known>,
    /// A name the hosted registry describes.
    listed: Option<registry::Entry>,
    /// Why the repository came from a GitHub search, when it did.
    searched: Option<&'static str>,
}

/// Works out which repository `source` means, and what is already known about it.
async fn resolve_source(
    session: &Session,
    source: &str,
    files_given: bool,
    preview: Preview,
) -> Result<Source> {
    // A name this tool knows needs neither a search nor `--files`. Anything explicit the user
    // passed still wins.
    let known = if files_given {
        None
    } else {
        known::find(source)
    };

    // Then the hosted registry, which is what makes `vendor add fd` work without a repository or
    // a `--files` list. A registry that cannot be reached is a miss, not a failure: the search
    // still works, and so does `vendor add owner/repo`.
    //
    // A name the registry knows but cannot install here fails outright. Searching GitHub for it
    // would find the same project, with no files to take from it.
    // `name:variant/flavor` names a registry program, though it may hold a `/`.
    let variant = source.contains(':') && !source.contains("://");
    if variant && files_given {
        bail!("'{source}' takes its files from the program registry, so it can't take --files");
    }
    let bare_name = !files_given
        && known.is_none()
        && !is_github_url(source)
        && (variant || !is_owner_repo_shorthand(source));
    let (listed, unlisted) = if bare_name {
        look_up_registry(source, preview).await?
    } else {
        (None, NOT_LISTED)
    };

    let mut searched = None;
    let repository = if let Some(known) = known.as_ref() {
        Some(known.repository.to_owned())
    } else if let Some(listed) = listed.as_ref() {
        listed.repository.clone()
    } else if variant {
        bail!(
            "'{source}' names a variant, but {} {unlisted}",
            source.split(':').next().unwrap_or(source)
        );
    } else if is_github_url(source) {
        Some(source.to_owned())
    } else if is_owner_repo_shorthand(source) {
        Some(format!("https://github.com/{source}"))
    } else if preview.offline {
        bail!(
            "'{source}' {unlisted}, and --offline can't search GitHub for it. Name it as owner/repo"
        );
    } else {
        let found = search_github(session, source, unlisted).await?;
        searched = Some(unlisted);
        Some(found)
    };

    Ok(Source {
        repository,
        known,
        listed,
        searched,
    })
}

/// Why a bare name fell through to the GitHub search.
const NOT_LISTED: &str = "is not in the program registry";
const REGISTRY_UNREACHABLE: &str = "could not be looked up in the program registry";

/// Looks `source` up in the hosted registry, or only in the cached copy with `--offline`.
///
/// Returns the entry, if any, and the reason to give if the search after it also misses.
async fn look_up_registry(
    source: &str,
    preview: Preview,
) -> Result<(Option<registry::Entry>, &'static str)> {
    let loaded = if preview.offline {
        registry::load_cached().await
    } else {
        registry::load(preview.refresh).await
    };
    let registry = match loaded {
        Ok(registry) => registry,
        Err(error) => {
            ui::warning(error);
            return Ok((None, REGISTRY_UNREACHABLE));
        }
    };
    match registry.entry(source) {
        Ok(entry) => {
            if entry.is_none() {
                suggest(&registry, source);
            }
            Ok((entry, NOT_LISTED))
        }
        // Only a program this host can't run has others to suggest instead.
        Err(error @ VendorError::RegistryUnsupportedHost { .. }) => {
            Err(match instead(&registry, source) {
                Some(others) => anyhow::anyhow!("{error} - try {others} instead"),
                None => error.into(),
            })
        }
        Err(error) => Err(error.into()),
    }
}

/// Searches GitHub for `source`, the last resort for a bare name.
///
/// A miss also says why the registry missed first.
async fn search_github(session: &Session, source: &str, unlisted: &'static str) -> Result<String> {
    let found = session
        .github
        .find_repo_url(source)
        .await
        .map_err(|error| match error {
            VendorError::NoSearchResults(_) => VendorError::NotFoundAnywhere {
                typed: source.to_owned(),
                why: unlisted,
            },
            VendorError::NoSearchResultsDidYouMean { suggestion, .. } => {
                VendorError::NotFoundAnywhereDidYouMean {
                    typed: source.to_owned(),
                    why: unlisted,
                    suggestion,
                }
            }
            other => other,
        })?;
    Ok(found)
}

/// Names registry programs close to `typed`, which the registry does not know.
///
/// Only a hint: the GitHub search still runs afterwards, since `typed` may well be a repository.
fn suggest(registry: &registry::Registry, typed: &str) {
    let close = registry::search::suggest(registry, typed);
    let Some((last, rest)) = close.split_last() else {
        return;
    };
    let names = if rest.is_empty() {
        (*last).to_owned()
    } else {
        format!("{} or {last}", rest.join(", "))
    };
    ui::info(format!(
        "'{typed}' is not in the program registry - did you mean {names}? `vendor search` lists them all"
    ));
}

/// Registry programs that do the job of `typed` and install on this host, joined for a hint.
///
/// `tmux` has no Windows build, but `psmux` mentions tmux and has one.
fn instead(registry: &registry::Registry, typed: &str) -> Option<String> {
    let (canonical, _) = registry.find(typed)?;
    let host = registry::resolve::host();
    let others: Vec<&str> = registry::search::search(registry, canonical)
        .into_iter()
        .filter(|(name, program)| *name != canonical && program.covers(&host))
        .map(|(name, _)| name)
        .take(3)
        .collect();
    (!others.is_empty()).then(|| others.join(" or "))
}

/// How much of an install to actually perform.
#[derive(Clone, Copy)]
pub(super) struct Preview {
    /// Re-check the registry rather than trusting the cached copy.
    pub(super) refresh: bool,
    /// Resolve and report, but download nothing and write nothing.
    pub(super) dry_run: bool,
    /// With `dry_run`, ask the network nothing: the cached registry only, and no GitHub search.
    pub(super) offline: bool,
}

/// `vendor install <url/name...>` - every operand in turn.
///
/// Sequential and fail-fast, like the `update <names>` and `uninstall <names>` loops: an install
/// writes the config as it goes, so stopping at the first failure leaves a config that says
/// exactly which sources got as far as being installed.
///
/// Both argument checks below run before the first install, so a mistake never lands
/// half a run.
pub(super) async fn install_all(
    session: &mut Session,
    sources: &[String],
    name: Option<String>,
    files: Option<Vec<String>>,
    preview: Preview,
) -> Result<()> {
    // `-n` names one entry and `-f` describes one entry's files. Spreading either across
    // several sources would either collide or quietly give unrelated repositories the same file
    // list, so neither is guessed at.
    if sources.len() > 1 {
        if name.is_some() {
            bail!(CliError::SingleSourceOption("-n or --name"));
        }
        if files.is_some() {
            bail!(CliError::SingleSourceOption("-f or --files"));
        }
    }

    let operands: Vec<(&str, Option<&str>)> =
        sources.iter().map(|arg| source::split(arg)).collect();

    // The reference's second operand was a version. Every operand is a source now, so without
    // this `vendor add owner/repo v1.0.0` would search GitHub for a repository named `v1.0.0`.
    // Only after the first operand: a lone version-shaped source has nothing to be attached to,
    // and a repository really could be named that.
    for (index, (candidate, version)) in operands.iter().enumerate().skip(1) {
        if version.is_none() && source::looks_like_bare_version(candidate) {
            bail!(CliError::VersionAsSource {
                version: (*candidate).to_owned(),
                suggestion: format!("{}@{candidate}", operands[index - 1].0),
            });
        }
    }

    for (source, version) in operands {
        install(
            session,
            source,
            version.map(str::to_owned),
            name.clone(),
            files.clone(),
            preview,
        )
        .await?;
    }
    if preview.dry_run {
        super::report::print_nothing_written();
    }
    Ok(())
}

async fn install(
    session: &mut Session,
    source: &str,
    version: Option<String>,
    name: Option<String>,
    files: Option<Vec<String>>,
    preview: Preview,
) -> Result<()> {
    let source = &real_source(&session.workspace, source, files.is_some());
    let Source {
        repository,
        known,
        listed,
        searched,
    } = resolve_source(session, source, files.is_some(), preview).await?;

    let Some(repository) = repository else {
        let listed = listed.expect("only a registry entry comes without a repository");
        return install_listed_url(session, listed, version, name, preview).await;
    };
    if !is_github_url(&repository) {
        bail!(CliError::InvalidGitHubUrlQuoted(repository));
    }

    let name = name.filter(|n| !n.is_empty());
    let named = name.is_some();
    let name = entry_name(&session.workspace, name, listed.as_ref(), &repository)?;
    refuse_an_alias(&session.workspace, &name)?;

    // `add` never repoints an entry, so a name holding another repository, or any `url`, is a
    // clash. A `url` on github.com can name this very repository and still be a url entry.
    if let Some(entry) = session.workspace.dependencies.get(&name)
        && let Some(held) = entry.repository.as_deref().or(entry.url.as_deref())
        && (entry.is_url() || !same_repository(held, &repository))
    {
        bail!(CliError::NameTaken {
            name,
            held: held.to_owned(),
            repository,
        });
    }

    if session
        .workspace
        .dependencies
        .get(&name)
        .is_some_and(|entry| entry.locked == Some(true))
    {
        bail!(VendorError::DependencyLocked(name));
    }

    let Base {
        existing,
        neighbour,
    } = Base::find(
        &session.workspace,
        &name,
        &repository,
        files.is_some(),
        listed.is_some(),
    );

    // Only `-n` asks for a second entry. Any other name was derived from the source.
    if !named && let Some(neighbour) = neighbour.as_ref() {
        bail!(neighbour.duplicate(repository));
    }

    let own = session.workspace.dependencies.contains_key(&name);
    let files = chosen_files(files, &existing, own, known.as_ref(), listed.as_ref());
    if files.as_ref().is_none_or(Vec::is_empty) {
        // A searched repository is a guess, so say how it was reached before asking for files.
        if let Some(why) = searched {
            bail!(CliError::SearchedRepositoryNeedsFiles {
                typed: source.to_owned(),
                why,
                repository: repository.clone(),
            });
        }
        bail!(CliError::MissingFilesOption);
    }

    // Said only now, once the command is known to have something to install.
    if let Some(warning) = neighbour.and_then(|n| n.warning(&name, &repository)) {
        ui::warning(warning);
    }

    let entry = merge_install_entry(
        existing,
        &session.workspace.defaults,
        repository,
        files,
        |entry| {
            if !own {
                fill_from_source(
                    entry,
                    &session.workspace,
                    &name,
                    known.as_ref(),
                    listed.as_ref(),
                );
            }
        },
    );
    let dependency = entry.validate_and_resolve(&name)?;
    let mut options = InstallOptions::default();
    options.should_update = version.is_none();
    options.new_version = version;

    if preview.dry_run {
        return Box::pin(report_plan(
            session,
            &name,
            entry,
            dependency,
            &options,
            preview.offline,
        ))
        .await;
    }

    super::trusting!(Box::pin(session.install(dependency.clone(), options.clone())).await)?;
    Ok(())
}

/// `vendor add <name>` for a registry program that downloads from a `url`.
///
/// Shorter than the GitHub path: an existing entry is found by name only, because a `url` has no
/// `owner/repo` to match a neighbour by.
async fn install_listed_url(
    session: &mut Session,
    mut listed: registry::Entry,
    version: Option<String>,
    name: Option<String>,
    preview: Preview,
) -> Result<()> {
    let url = listed.url.clone().unwrap_or_default();
    let name = name
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| listed.name.clone());
    refuse_an_alias(&session.workspace, &name)?;
    let existing = session.workspace.dependencies.get(&name).cloned();
    let new = existing.is_none();

    // `add` never repoints an entry, so a name holding a repository, or another `url`, is a
    // clash.
    if let Some(held) = existing.as_ref().and_then(|entry| {
        entry
            .repository
            .clone()
            .or_else(|| entry.url.clone().filter(|held| *held != url))
    }) {
        bail!(CliError::NameTaken {
            name,
            held,
            repository: url,
        });
    }
    if existing
        .as_ref()
        .is_some_and(|entry| entry.locked == Some(true))
    {
        bail!(VendorError::DependencyLocked(name));
    }

    // An entry already in the config keeps what it says. The registry fills the rest.
    let existing = existing.unwrap_or_default();
    let installer = listed_installer(&listed);
    let listed_shortcut = listed.shortcut.clone();
    let aliases = std::mem::take(&mut listed.aliases);
    let kept_files = existing.files.clone().filter(|files| !files.is_empty());
    // `bin` names files inside the registry's layout, so it comes with the registry's files.
    let bin = if kept_files.is_some() {
        existing.bin.clone()
    } else {
        Some(std::mem::take(&mut listed.bin)).filter(|bin| !bin.is_empty())
    };
    let shortcut = existing
        .shortcut
        .clone()
        .or_else(|| listed_shortcut.filter(|_| kept_files.is_none()));
    let files = kept_files.unwrap_or(listed.files);
    let mut entry = RawDependency {
        url: Some(url),
        latest: existing.latest.clone().or(listed.latest),
        files: Some(files),
        bin,
        shortcut,
        // A new entry says it installs nothing, so a default `install` can't claim it.
        install: existing
            .install
            .clone()
            .or(installer)
            .or_else(|| new.then_some(serde_json::Value::Bool(false))),
        ..existing
    };
    if new {
        entry.alias = new_aliases(&session.workspace, &name, aliases);
    }
    entry.apply_defaults(&session.workspace.defaults);
    let dependency = entry.validate_and_resolve(&name)?;
    let mut options = InstallOptions::default();
    options.should_update = version.is_none();
    options.new_version = version;

    if preview.dry_run {
        return Box::pin(report_plan(
            session,
            &name,
            entry,
            dependency,
            &options,
            preview.offline,
        ))
        .await;
    }
    super::trusting!(Box::pin(session.install(dependency.clone(), options.clone())).await)?;
    Ok(())
}

/// The source `add` works from. A bare alias means the entry it names, so the rest of `add` sees
/// the real name.
fn real_source(workspace: &Workspace, source: &str, files_given: bool) -> String {
    match workspace.dependency_name(source) {
        Some(real)
            if !files_given
                && real != source
                && !is_github_url(source)
                && !is_owner_repo_shorthand(source) =>
        {
            real.to_owned()
        }
        _ => source.to_owned(),
    }
}

/// Refuses `name` when it is another entry's alias, since an entry under it would clash.
fn refuse_an_alias(workspace: &Workspace, name: &str) -> Result<()> {
    match workspace.dependency_name(name) {
        Some(owner) if owner != name => bail!(CliError::NameIsAlias {
            name: name.to_owned(),
            owner: owner.to_owned(),
        }),
        _ => Ok(()),
    }
}

/// The config entry a new install builds on.
///
/// Files may be inherited from an entry under this name, or from any entry pointing at the same
/// repository - the reference looks in both places.
struct Base {
    /// The entry under this name, else the neighbour's files, else an empty entry.
    existing: RawDependency,
    /// The entry already vendoring this repository, when there is none under this name.
    neighbour: Option<Neighbour>,
}

impl Base {
    fn find(
        workspace: &Workspace,
        name: &str,
        repository: &str,
        files_given: bool,
        registry_program: bool,
    ) -> Self {
        if let Some(existing) = workspace.dependencies.get(name) {
            return Self {
                existing: existing.clone(),
                neighbour: None,
            };
        }
        // A named registry program describes its own assets even when another program
        // comes from the same repository (for example, 7z and 7zip).
        if registry_program {
            return Self {
                existing: RawDependency::default(),
                neighbour: None,
            };
        }
        let neighbour = workspace.dependencies.iter().find(|(_, dependency)| {
            dependency
                .repository
                .as_deref()
                .is_some_and(|url| same_repository(url, repository))
        });
        match neighbour {
            // Only the files carry over. The rest places and pins the neighbour's own install.
            Some((key, dependency)) => Self {
                existing: RawDependency {
                    files: dependency.files.clone(),
                    ..RawDependency::default()
                },
                neighbour: Some(Neighbour {
                    name: key.clone(),
                    locked: dependency.locked == Some(true),
                    lends_files: !files_given
                        && dependency.files.as_deref().is_some_and(|f| !f.is_empty()),
                }),
            },
            None => Self {
                existing: RawDependency::default(),
                neighbour: None,
            },
        }
    }
}

/// Whether two GitHub URLs name one repository, however each is spelled.
fn same_repository(a: &str, b: &str) -> bool {
    match (
        owner_and_name_from_repo_url(a),
        owner_and_name_from_repo_url(b),
    ) {
        (Ok(a), Ok(b)) => {
            a.owner.eq_ignore_ascii_case(&b.owner) && a.name.eq_ignore_ascii_case(&b.name)
        }
        _ => false,
    }
}

/// The files the new entry lists, in precedence order.
///
/// `--files` wins. Otherwise an entry already in the config describes itself, and failing that a
/// known name or the registry does.
fn chosen_files(
    given: Option<Vec<String>>,
    existing: &RawDependency,
    own: bool,
    known: Option<&known::Known>,
    listed: Option<&registry::Entry>,
) -> Option<Vec<FileEntry>> {
    if let Some(given) = given {
        return Some(given.into_iter().map(FileEntry::Simple).collect());
    }
    // A variant adds its files to the ones the entry already has, so one entry holds them all.
    // Only an entry kept under this very name: a neighbour's files belong to the neighbour.
    if let (Some(listed), Some(files), true) = (
        listed.filter(|listed| listed.variant.is_some()),
        &existing.files,
        own,
    ) {
        let mut files = files.clone();
        for file in &listed.files {
            if existing.installs_fonts() && merge_font_members(&mut files, file) {
                continue;
            }
            if !files.contains(file) {
                files.push(file.clone());
            }
        }
        return Some(files);
    }
    existing
        .files
        .clone()
        .or_else(|| known.map(|known| known.files.clone()))
        .or_else(|| listed.map(|listed| listed.files.clone()))
}

/// Adds another flavor from the same font archive. Older entries use explicit destinations.
fn merge_font_members(files: &mut [FileEntry], addition: &FileEntry) -> bool {
    use vendorfiles_core::model::FileTarget;
    let FileEntry::Mapped(asset) = addition else {
        return false;
    };
    let Some((archive, FileTarget::ExtractList(members))) = asset.first() else {
        return false;
    };
    if asset.len() != 1 || members.iter().any(|m| m.contains('/')) {
        return false;
    }
    let Some(target) = files.iter_mut().find_map(|entry| match entry {
        FileEntry::Mapped(assets) => assets.get_mut(archive),
        FileEntry::Simple(_) => None,
    }) else {
        return false;
    };
    match target {
        FileTarget::ExtractList(held) => {
            for member in members {
                if !held.contains(member) {
                    held.push(member.clone());
                }
            }
        }
        FileTarget::ExtractMap(held) => {
            for member in members {
                held.entry(member.clone()).or_insert_with(|| {
                    if member.contains(['*', '?']) {
                        "./".to_owned()
                    } else {
                        member.clone()
                    }
                });
            }
        }
        FileTarget::Rename(_) | FileTarget::Selected(_) => return false,
    }
    true
}

/// Fills in what a known name or registry entry says about a new entry.
fn fill_from_source(
    entry: &mut RawDependency,
    workspace: &Workspace,
    name: &str,
    known: Option<&known::Known>,
    listed: Option<&registry::Entry>,
) {
    let offered = known
        .map(|known| {
            known
                .aliases
                .iter()
                .map(|&alias| alias.to_owned())
                .collect()
        })
        .or_else(|| listed.map(|listed| listed.aliases.clone()))
        .unwrap_or_default();
    entry.alias = new_aliases(workspace, name, offered);

    // Where a known dependency belongs, unless the config already says.
    if entry.vendor_folder.is_none()
        && let Some(known) = known
    {
        entry.vendor_folder.clone_from(&known.folder);
    }
    if let Some(listed) = listed {
        if entry.release_regex.is_none() {
            entry.release_regex.clone_from(&listed.release_regex);
        }
        if entry.hash_version_file.is_none() && listed.hash_version_file == Some(true) {
            entry.hash_version_file = Some(HashVersionFile::Flag(true));
        }
        // A program with no installer says so, so a default `install` can't claim it.
        if entry.install.is_none() {
            entry.install =
                Some(listed_installer(listed).unwrap_or(serde_json::Value::Bool(false)));
        }
        // A shortcut names files inside the registry's layout, so it comes with its files.
        if entry.shortcut.is_none() && entry.files.as_ref() == Some(&listed.files) {
            entry.shortcut.clone_from(&listed.shortcut);
        }
        // A program that works in one place only, like an agent skill, names its folder. It
        // outranks `default`, which can't know that, and the entry is new, so nothing else set it.
        if listed.vendor_folder.is_some() {
            entry.vendor_folder.clone_from(&listed.vendor_folder);
        }
        // `bin` names files inside the registry's layout, so it comes with the registry's files.
        if entry.bin.is_none()
            && !listed.bin.is_empty()
            && entry.files.as_ref() == Some(&listed.files)
        {
            entry.bin = Some(listed.bin.clone());
        }
    }
}

/// The aliases a new entry under `name` takes from `offered`, leaving out any already in use.
fn new_aliases(workspace: &Workspace, name: &str, offered: Vec<String>) -> Option<Aliases> {
    let aliases: Vec<String> = offered
        .into_iter()
        .filter(|alias| alias != name && !workspace.is_taken(alias))
        .collect();
    (!aliases.is_empty()).then_some(Aliases(aliases))
}

/// A registry entry's installer, as the config's `install` key writes it.
fn listed_installer(listed: &registry::Entry) -> Option<serde_json::Value> {
    listed
        .install
        .as_ref()
        .map(vendorfiles_core::installer::InstallKey::as_value)
}

/// The key an entry takes: `-n`, else the entry a variant joins, else the registry's name, else the
/// repository's.
fn entry_name(
    workspace: &Workspace,
    name: Option<String>,
    listed: Option<&registry::Entry>,
    repository: &str,
) -> Result<String> {
    if let Some(name) = name {
        return Ok(name);
    }
    if let Some(home) = listed
        .filter(|listed| listed.variant.is_some())
        .and_then(|_| variant_home(workspace, repository))
    {
        return Ok(home);
    }
    // A registry entry names itself, so `vendor add rg` keys the entry `ripgrep` - the canonical
    // name, not the alias that was typed.
    Ok(match listed {
        Some(listed) => listed.name.clone(),
        None => owner_and_name_from_repo_url(repository)?.name,
    })
}

/// The key of the entry that already holds `repository`'s variants, whatever it is named.
pub(super) fn variant_home(workspace: &Workspace, repository: &str) -> Option<String> {
    workspace
        .dependencies
        .iter()
        .find(|(_, entry)| {
            entry
                .repository
                .as_deref()
                .is_some_and(|held| same_repository(held, repository))
        })
        .map(|(name, _)| name.clone())
}

/// An entry under a different name that already vendors the same repository.
#[derive(Debug)]
struct Neighbour {
    name: String,
    locked: bool,
    /// Whether the new entry takes its files from this one.
    lends_files: bool,
}

impl Neighbour {
    fn duplicate(&self, repository: String) -> CliError {
        let name = self.name.clone();
        // `update` refuses a locked entry, so it is no advice for one.
        let advice = if self.locked {
            format!("'{name}' is locked, so unlock it to update it")
        } else {
            format!("Run `vendor update {name}` to update it")
        };
        CliError::AlreadyVendored {
            repository,
            name,
            advice,
        }
    }

    /// What to warn about, or `None` when the new entry borrows nothing.
    fn warning(&self, name: &str, repository: &str) -> Option<String> {
        let neighbour = &self.name;
        self.lends_files.then(|| {
            format!(
                "'{neighbour}' already vendors {repository}, so '{name}' inherits its files. \
                 Pass --files to describe '{name}' separately."
            )
        })
    }
}

fn merge_install_entry(
    existing: RawDependency,
    defaults: &DefaultOptions,
    repository: String,
    files: Option<Vec<FileEntry>>,
    fill: impl FnOnce(&mut RawDependency),
) -> RawDependency {
    let mut entry = RawDependency { files, ..existing };
    entry.repository.get_or_insert(repository);
    fill(&mut entry);
    entry.apply_defaults(defaults);
    entry
}

/// `install --dry-run`: the entry as it would be written, then what installing it would do.
async fn report_plan(
    session: &Session,
    name: &str,
    mut entry: RawDependency,
    dependency: vendorfiles_core::Dependency,
    options: &InstallOptions,
    offline: bool,
) -> Result<()> {
    // Boxed: the plan holds every lookup an install makes first.
    let plan = Box::pin(session.plan_install(dependency, options, offline)).await?;

    // The entry is written with the version the install settles on.
    let version = Some(plan.version.clone()).filter(|version| !version.is_empty());
    if version.is_some() {
        entry.version.clone_from(&version);
    }
    // Shown as written, without what the `default` block supplies.
    entry.strip_defaults(&session.workspace.defaults);
    let rendered = render_entry(&session.workspace, name, &entry)?;

    let config = session.workspace.file.display_path();
    match &version {
        Some(version) => ui::info(format!("{name} {version} would be added to {config} as:")),
        None => ui::info(format!("{name} would be added to {config} as:")),
    }
    vendorfiles_core::progress::print_out(&rendered);
    super::report::print_details(&plan);
    Ok(())
}

/// `entry` under `name`, written the way the config's own format would hold it.
fn render_entry(workspace: &Workspace, name: &str, entry: &RawDependency) -> Result<String> {
    let settings = &workspace.file.settings;
    if settings.format == ConfigFormat::Json {
        let value = entry
            .config_value()
            .map_err(|source| VendorError::SerializeConfig {
                path: name.to_owned(),
                message: source.to_string(),
            })?;
        return Ok(serde_json::to_string_pretty(
            &serde_json::json!({ name: value }),
        )?);
    }
    let mut document = ConfigDocument::parse(settings.format, "", &settings.path)?;
    document.upsert_dependency(name, entry)?;
    Ok(document.render())
}

#[cfg(test)]
mod tests {
    use super::{Neighbour, merge_install_entry};
    use vendorfiles_core::model::{DefaultOptions, RawDependency};

    fn defaults(json: &str) -> DefaultOptions {
        serde_json::from_str(json).expect("valid default block")
    }

    fn files(list: &[&str]) -> Vec<vendorfiles_core::FileEntry> {
        list.iter()
            .map(|f| vendorfiles_core::FileEntry::Simple((*f).to_owned()))
            .collect()
    }

    #[test]
    fn a_dependency_the_config_never_listed_still_inherits_the_default_block() {
        // The reported bug: the first `vendor add` ignored `default.vendorFolder`, so the file
        // landed in a folder named after the dependency, and the second run - which read the
        // entry back from the config with defaults applied - used a different folder.
        let entry = merge_install_entry(
            RawDependency::default(),
            &defaults(r#"{"vendorFolder": "{vendorFolder}", "locked": false}"#),
            "https://github.com/mvdan/sh".to_owned(),
            Some(files(&["{release}/shfmt_v{version}_windows_amd64.exe"])),
            |_| {},
        );
        assert_eq!(entry.vendor_folder.as_deref(), Some("{vendorFolder}"));
        assert_eq!(entry.locked, Some(false));
    }

    #[test]
    fn the_second_run_resolves_to_the_same_entry_as_the_first() {
        let block = defaults(r#"{"vendorFolder": "{vendorFolder}"}"#);
        let repository = "https://github.com/mvdan/sh".to_owned();
        let requested = Some(files(&["{release}/shfmt_v{version}_windows_amd64.exe"]));

        let first = merge_install_entry(
            RawDependency::default(),
            &block,
            repository.clone(),
            requested.clone(),
            |_| {},
        );
        // What the first run wrote to the config, as `Workspace::load` would hand it back:
        // only the keys specific to the dependency, with the defaults folded in again.
        let mut from_config = RawDependency {
            version: Some("v3.13.1".to_owned()),
            repository: Some(repository.clone()),
            files: requested.clone(),
            ..RawDependency::default()
        };
        from_config.apply_defaults(&block);
        let second = merge_install_entry(from_config, &block, repository, requested, |_| {});

        assert_eq!(first.vendor_folder, second.vendor_folder);
        assert_eq!(first.files, second.files);
        assert_eq!(first.repository, second.repository);
    }

    #[test]
    fn an_explicit_value_beats_the_default_block() {
        let entry = merge_install_entry(
            RawDependency {
                vendor_folder: Some("./somewhere-else".to_owned()),
                ..RawDependency::default()
            },
            &defaults(r#"{"vendorFolder": "{vendorFolder}"}"#),
            "https://github.com/a/b".to_owned(),
            Some(files(&["LICENSE"])),
            |_| {},
        );
        assert_eq!(entry.vendor_folder.as_deref(), Some("./somewhere-else"));
    }

    #[test]
    fn a_configured_repository_url_is_not_rewritten_by_the_shorthand() {
        let entry = merge_install_entry(
            RawDependency {
                repository: Some("https://github.com/mvdan/sh".to_owned()),
                ..RawDependency::default()
            },
            &DefaultOptions::default(),
            "https://www.github.com/mvdan/sh".to_owned(),
            Some(files(&["LICENSE"])),
            |_| {},
        );
        assert_eq!(
            entry.repository.as_deref(),
            Some("https://github.com/mvdan/sh")
        );
    }

    #[test]
    fn files_fall_back_to_the_default_block_when_none_are_given() {
        let entry = merge_install_entry(
            RawDependency::default(),
            &defaults(r#"{"files": ["LICENSE"]}"#),
            "https://github.com/a/b".to_owned(),
            None,
            |_| {},
        );
        assert_eq!(entry.files, Some(files(&["LICENSE"])));
    }

    fn neighbour(lends_files: bool) -> Neighbour {
        Neighbour {
            name: "first".to_owned(),
            locked: false,
            lends_files,
        }
    }

    #[test]
    fn a_neighbour_lending_files_is_named() {
        assert_eq!(
            neighbour(true).warning("second", "https://github.com/a/b"),
            Some(
                "'first' already vendors https://github.com/a/b, so 'second' inherits its files. \
                 Pass --files to describe 'second' separately."
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_neighbour_lending_nothing_is_not_mentioned() {
        assert_eq!(
            neighbour(false).warning("second", "https://github.com/a/b"),
            None
        );
    }
}
