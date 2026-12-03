//! Turning a registry entry into config for *this* host.
//!
//! `{release}`, `{version}`, `{tag}` and `{url}` belong to the config layer and are left alone,
//! so the entry that gets written keeps resolving new versions afterwards. Only the
//! host-dependent placeholders are expanded here.

use indexmap::IndexMap;

use super::schema::{Explicit, Member, Program, Target};
use crate::error::{Result, VendorError};
use crate::installer::InstallKey;
use crate::model::{FileEntry, FileTarget};
use crate::selection::{is_asset_pattern, is_member_selection};
use crate::template::{is_http_url, replace_version};

/// The host key a registry entry is looked up under: `windows-x86_64`, `macos-aarch64`, …
///
/// Taken straight from what the compiler reports, so there is no mapping table to drift.
#[must_use]
pub fn host() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Whether a host key names Windows.
///
/// Taken from the key rather than from `cfg!`, so resolving an entry for another platform gives
/// that platform's answer. That is what lets one machine check every host in the registry.
fn is_windows(host: &str) -> bool {
    host.starts_with("windows")
}

/// The archive extension that platform's releases conventionally use.
fn archive_extension(host: &str) -> &'static str {
    if is_windows(host) { ".zip" } else { ".tar.gz" }
}

/// The executable suffix on that platform.
fn executable_suffix(host: &str) -> &'static str {
    if is_windows(host) { ".exe" } else { "" }
}

/// A registry entry resolved for this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The canonical name, which becomes the config key.
    pub name: String,
    /// The variant chosen, as typed after `name:`, for a program that ships variants.
    pub variant: Option<String>,
    /// The program's other names, which a new config entry keeps.
    pub aliases: Vec<String>,
    /// The repository to install from, for a GitHub program.
    pub repository: Option<String>,
    /// The `url` to install from, for a program that is not on GitHub.
    pub url: Option<String>,
    pub latest: Option<crate::model::Latest>,
    /// The `files` array to write.
    pub files: Vec<FileEntry>,
    /// Which tags count as releases, when the repository publishes several trains.
    pub release_regex: Option<String>,
    /// Whether to track a repository file by commit.
    pub hash_version_file: Option<bool>,
    /// How to run the download as an installer, for a program that ships one.
    pub install: Option<InstallKey>,
    /// Menu shortcuts, as the config's `shortcut` takes them.
    pub shortcut: Option<serde_json::Value>,
    /// The installed files to expose as commands, relative to the dependency folder.
    pub bin: Vec<String>,
    /// Where the files land, for a program that works in one place only.
    pub vendor_folder: Option<String>,
}

/// Resolves `program` for the given host key.
///
/// # Errors
///
/// Returns [`VendorError::RegistryUnsupportedHost`] when the entry lists no asset for this host,
/// and [`VendorError::RegistryInvalidEntry`] when it is malformed or names an output that would
/// escape the vendor folder.
pub fn for_host(name: &str, program: &Program, host: &str) -> Result<Entry> {
    check_source(name, program)?;
    check_vendor_folder(name, program)?;
    if let Some(path) = program.path.as_ref() {
        if !program.bin.is_empty() {
            return Err(VendorError::RegistryInvalidEntry {
                name: name.to_owned(),
                reason: "'path' vendors one repository file, so it has no tree for 'bin'"
                    .to_owned(),
            });
        }
        if !program.targets.is_empty() || program.asset.is_some() || program.member.is_some() {
            return Err(VendorError::RegistryInvalidEntry {
                name: name.to_owned(),
                reason: "'path' vendors a repository file, so it cannot also define 'asset', \
                         'member' or 'targets'"
                    .to_owned(),
            });
        }
        return repository_file(name, program, path);
    }

    let Some(target) = program.targets.get(host) else {
        return Err(VendorError::RegistryUnsupportedHost {
            name: name.to_owned(),
            host: host.to_owned(),
        });
    };

    let assets: Vec<Wanted> = match target {
        Target::Explicit(explicit) => vec![spelled_out(explicit, program)],
        Target::Several(several) => {
            if several.is_empty() {
                return Err(VendorError::RegistryInvalidEntry {
                    name: name.to_owned(),
                    reason: format!("target '{host}' names no asset to fetch"),
                });
            }
            several
                .iter()
                .map(|explicit| spelled_out(explicit, program))
                .collect()
        }
        Target::Triple(triple) => {
            let Some(asset) = program.asset.as_ref() else {
                return Err(VendorError::RegistryInvalidEntry {
                    name: name.to_owned(),
                    reason: format!(
                        "target '{host}' names the triple '{triple}', so the entry needs a \
                         top-level 'asset' pattern"
                    ),
                });
            };
            let expanded = |pattern: &String| expand(pattern, triple, host);
            vec![Wanted {
                asset: expand(asset, triple, host),
                member: program
                    .member
                    .as_ref()
                    .map(|member| expand_member(member, triple, host)),
                named: program.output.as_ref().map(expanded),
            }]
        }
    };

    // One `files` element per asset, which is how a config written by hand reads: each entry is
    // one download, and what happens to it sits underneath.
    let files = assets
        .into_iter()
        .map(
            |Wanted {
                 asset,
                 member,
                 named,
             }| {
                let target = match member {
                    // No member: the asset is the binary itself, saved under its own name or the one
                    // `as` gives it. A pattern's matches change names, so it needs `as`.
                    None if named.is_none() && is_asset_pattern(&asset) => {
                        return Err(VendorError::RegistryInvalidEntry {
                            name: name.to_owned(),
                            reason: format!(
                                "asset '{asset}' is a pattern, so it needs 'as' to name the file"
                            ),
                        });
                    }
                    None => {
                        FileTarget::Rename(output_name(name, named.as_ref().unwrap_or(&asset))?)
                    }
                    Some(member) => {
                        let members = extraction(name, &member, named.as_ref())?;
                        if matches!(member, Member::Many(_))
                            && members.keys().all(|path| !path.contains('/'))
                            && program.install.as_ref().is_some_and(InstallKey::is_font)
                        {
                            FileTarget::ExtractList(members.into_keys().collect())
                        } else {
                            FileTarget::ExtractMap(members)
                        }
                    }
                };
                Ok(FileEntry::Mapped(
                    std::iter::once((asset, target)).collect(),
                ))
            },
        )
        .collect::<Result<Vec<_>>>()?;
    finish(name, program, host, files)
}

/// The entry for one host's files: an installer on Windows, else the files, in a tree for `bin`.
fn finish(name: &str, program: &Program, host: &str, files: Vec<FileEntry>) -> Result<Entry> {
    // Installers run on Windows only and packages on Linux only. Elsewhere the same entry keeps
    // its files. Fonts install everywhere.
    let installer = program.install.clone().filter(|key| {
        let package = key
            .options()
            .is_some_and(|options| options.kind == Some(crate::installer::InstallerKind::Package));
        key.is_font() || (package && host.starts_with("linux")) || (!package && is_windows(host))
    });
    let runs_installer = installer.as_ref().and_then(InstallKey::options).is_some();
    let bin = program.bin_for(host);
    let tree = !(bin.is_empty() || runs_installer);
    let (files, bin) = if tree {
        into_tree(name, host, files, bin)?
    } else {
        (files, Vec::new())
    };
    no_file_written_twice(name, host, &files)?;
    if runs_installer {
        one_file_for_an_installer(name, host, &files)?;
    }
    if program.url.is_some() {
        every_asset_is_a_url(name, &files)?;
    }

    let mut entry = entry(name, program, files);
    entry.install = installer;
    entry.bin = bin;
    // A shortcut's paths are written as the program lays out its files: `{exe}` for the host,
    // and inside the tree when there is one.
    let tree = tree.then(|| tree_folder(name));
    entry.shortcut = entry.shortcut.take().map(|value| {
        map_strings(&value, &|path| {
            let path = path.replace("{exe}", executable_suffix(host));
            tree.as_ref()
                .map_or_else(|| path.clone(), |tree| format!("{tree}{path}"))
        })
    });
    Ok(entry)
}

/// `value` with `fill` applied to every string in it.
fn map_strings(value: &serde_json::Value, fill: &dyn Fn(&str) -> String) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => serde_json::Value::String(fill(text)),
        serde_json::Value::Array(items) => {
            items.iter().map(|item| map_strings(item, fill)).collect()
        }
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(key, item)| (key.clone(), map_strings(item, fill)))
            .collect(),
        other => other.clone(),
    }
}

/// The folder a program with `bin` keeps its tree in, inside the dependency folder.
fn tree_folder(name: &str) -> String {
    format!("libexec/{name}/")
}

/// Moves every output under the program's tree folder, and expands `bin` to match.
///
/// A folder on `PATH` would otherwise collect the tree's `src/` and `lib/` beside everyone else's
/// commands, and on Unix the tree's own folder could take the name a link needs.
fn into_tree(
    name: &str,
    host: &str,
    files: Vec<FileEntry>,
    bin: &[String],
) -> Result<(Vec<FileEntry>, Vec<String>)> {
    let tree = tree_folder(name);
    let under = |output: &str| {
        if output == "./" {
            tree.clone()
        } else {
            format!("{tree}{output}")
        }
    };
    let files: Vec<FileEntry> = files
        .into_iter()
        .map(|file| match file {
            FileEntry::Mapped(map) => FileEntry::Mapped(
                map.into_iter()
                    .map(|(asset, target)| {
                        let target = match target {
                            FileTarget::Rename(output) => FileTarget::Rename(under(&output)),
                            FileTarget::ExtractMap(members) => FileTarget::ExtractMap(
                                members
                                    .into_iter()
                                    .map(|(input, output)| (input, under(&output)))
                                    .collect(),
                            ),
                            other => other,
                        };
                        (asset, target)
                    })
                    .collect(),
            ),
            simple @ FileEntry::Simple(_) => simple,
        })
        .collect();
    let bin = bin
        .iter()
        .map(|command| {
            let command = command.replace("{exe}", executable_suffix(host));
            member_path(name, &command).map(|path| under(&path))
        })
        .collect::<Result<Vec<_>>>()?;
    let outputs =
        crate::lockfile::flat_files(&crate::lockfile::config_files_to_lock_files(&files, ""));
    crate::bin_links::check_for(name, &bin, &outputs, crate::bin_links::Os::of_host(host))?;
    Ok((files, bin))
}

/// The entry for `program`, with its source copied as written.
///
/// `{url}`, `{version}` and `{tag}` stay in place, so the written config keeps resolving.
fn entry(name: &str, program: &Program, files: Vec<FileEntry>) -> Entry {
    Entry {
        name: name.to_owned(),
        variant: None,
        aliases: program.aliases.clone(),
        repository: program.repository.clone(),
        url: program.url.clone(),
        latest: program.latest.clone(),
        files,
        release_regex: program.release_regex.clone(),
        hash_version_file: program.hash_version_file,
        install: program.install.clone(),
        shortcut: program.shortcut.clone(),
        bin: Vec::new(),
        vendor_folder: program.vendor_folder.clone(),
    }
}

/// Refuses a `vendorFolder` outside the home folder, or one that climbs out of it.
fn check_vendor_folder(name: &str, program: &Program) -> Result<()> {
    let Some(folder) = program.vendor_folder.as_deref() else {
        return Ok(());
    };
    let below_home = folder
        .strip_prefix("~/")
        .is_some_and(|rest| !rest.is_empty());
    let climbs = folder.split(['/', '\\']).any(|segment| segment == "..");
    if below_home && !climbs && !folder.contains(['{', '}']) {
        return Ok(());
    }
    Err(VendorError::RegistryInvalidEntry {
        name: name.to_owned(),
        reason: format!(
            "'vendorFolder' must be a folder under the home folder, like '~/.claude/skills/{name}', \
             not '{folder}'"
        ),
    })
}

/// [`for_host`], with a program's example variant chosen, as the registry checks resolve it.
///
/// # Errors
///
/// As [`for_host`] and [`Entry::choose_variant`].
pub fn example_for_host(name: &str, program: &Program, host: &str) -> Result<Entry> {
    let mut entry = for_host(name, program, host)?;
    let example = program
        .variants
        .as_ref()
        .map(|variants| variants.example.as_str());
    entry.choose_variant(program.variants.as_ref(), example)?;
    Ok(entry)
}

impl Entry {
    /// Fills `{variant}` and `{flavor}` with the variant `typed` after the name, as
    /// `variant/flavor`.
    ///
    /// # Errors
    ///
    /// A program with variants needs one, a program without them takes none, and a variant must
    /// be a plain name with a flavor the program lists.
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "`{variant}` and `{flavor}` are registry placeholders"
    )]
    pub fn choose_variant(
        &mut self,
        variants: Option<&super::schema::Variants>,
        typed: Option<&str>,
    ) -> Result<()> {
        let name = || self.name.clone();
        let (variants, typed) = match (variants, typed) {
            (None, None) => return Ok(()),
            (None, Some(typed)) => {
                return Err(VendorError::NoVariants {
                    name: name(),
                    typed: typed.to_owned(),
                });
            }
            (Some(variants), None) => {
                return Err(VendorError::NeedsVariant {
                    name: name(),
                    example: variants.example.clone(),
                });
            }
            (Some(variants), Some(typed)) => (variants, typed),
        };
        // A variant names part of a release asset, so a program off GitHub takes none.
        if self.url.is_some() {
            return Err(VendorError::VariantsNeedRelease { name: name() });
        }
        let (variant, flavor) = typed.split_once('/').unwrap_or((typed, ""));
        let plain = |text: &str| {
            !text.is_empty()
                && !text.starts_with('.')
                && !text.contains("..")
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        if !plain(variant) {
            return Err(VendorError::InvalidVariant {
                name: name(),
                typed: typed.to_owned(),
            });
        }
        let filled = match variants.flavors.get(flavor) {
            Some(filled) => filled.as_str(),
            None if flavor.is_empty() && variants.flavors.is_empty() => "",
            None if flavor.is_empty() => {
                return Err(VendorError::NeedsFlavor {
                    name: name(),
                    known: variants
                        .flavors
                        .keys()
                        .map(|key| format!("'{variant}/{key}'"))
                        .collect::<Vec<_>>()
                        .join(", "),
                });
            }
            None => {
                return Err(VendorError::UnknownFlavor {
                    name: name(),
                    flavor: flavor.to_owned(),
                    known: variants
                        .flavors
                        .keys()
                        .filter(|key| !key.is_empty())
                        .map(|key| format!("'{variant}/{key}'"))
                        .collect::<Vec<_>>()
                        .join(", "),
                });
            }
        };
        let fill = |text: &str| {
            text.replace("{variant}", variant)
                .replace("{flavor}", filled)
        };
        self.files = crate::model::map_file_strings(&self.files, &fill);
        self.url = self.url.as_deref().map(fill);
        self.bin = self.bin.iter().map(|bin| fill(bin)).collect();
        self.shortcut = self
            .shortcut
            .as_ref()
            .map(|value| map_strings(value, &fill));
        self.variant = Some(typed.to_owned());
        Ok(())
    }
}

/// Refuses an installer program whose host downloads anything but the one file it runs.
fn one_file_for_an_installer(name: &str, host: &str, files: &[FileEntry]) -> Result<()> {
    let count =
        crate::lockfile::flat_files(&crate::lockfile::config_files_to_lock_files(files, "")).len();
    if count == 1 {
        return Ok(());
    }
    Err(VendorError::RegistryInvalidEntry {
        name: name.to_owned(),
        reason: format!("an installer runs one downloaded file, but target '{host}' names {count}"),
    })
}

/// Refuses a program without exactly one of `repository` and `url`, and a `url` program that
/// sets a key only a repository can use.
fn check_source(name: &str, program: &Program) -> Result<()> {
    let refuse = |reason: &str| VendorError::RegistryInvalidEntry {
        name: name.to_owned(),
        reason: reason.to_owned(),
    };
    match (&program.repository, &program.url) {
        (Some(_), Some(_)) => Err(refuse("sets both 'repository' and 'url'; keep one")),
        (None, None) => Err(refuse("needs a 'repository' or a 'url'")),
        (Some(_), None) => Ok(()),
        (None, Some(_)) => {
            let repository_only = [
                ("path", program.path.is_some()),
                ("releaseRegex", program.release_regex.is_some()),
                ("hashVersionFile", program.hash_version_file.is_some()),
            ];
            match repository_only.iter().find(|(_, set)| *set) {
                Some((key, _)) => Err(refuse(&format!(
                    "'{key}' only applies to a 'repository' program"
                ))),
                None => Ok(()),
            }
        }
    }
}

/// Refuses a `url` program asset that is not a URL, like a `{release}/` one.
fn every_asset_is_a_url(name: &str, files: &[FileEntry]) -> Result<()> {
    let assets = files.iter().flat_map(|file| match file {
        FileEntry::Mapped(mapped) => mapped.keys().collect(),
        FileEntry::Simple(asset) => vec![asset],
    });
    for asset in assets {
        if !(asset.starts_with("{url}") || is_http_url(asset)) {
            return Err(VendorError::RegistryInvalidEntry {
                name: name.to_owned(),
                reason: format!("asset '{asset}' is not a URL"),
            });
        }
    }
    Ok(())
}

/// Refuses a host whose files would land on top of one another.
///
/// Two bare assets inheriting one program-level `as`, or two members sent to the same name, would
/// leave whichever arrived last and report success - the sort of entry that looks right until
/// someone wonders where the other file went.
///
/// # Errors
///
/// Returns [`VendorError::RegistryInvalidEntry`] naming the file that would be written twice.
fn no_file_written_twice(name: &str, host: &str, files: &[FileEntry]) -> Result<()> {
    let mut written = std::collections::HashSet::new();
    let outputs = files.iter().flat_map(|file| match file {
        FileEntry::Mapped(mapped) => mapped
            .values()
            .flat_map(|target| match target {
                FileTarget::Rename(output) => vec![output],
                FileTarget::ExtractList(list) => list.iter().collect(),
                FileTarget::ExtractMap(members) => members.values().collect(),
                FileTarget::Selected(declared) => declared
                    .values()
                    .flat_map(|matched| matched.values())
                    .collect(),
            })
            .collect(),
        FileEntry::Simple(_) => Vec::new(),
    });
    for output in outputs {
        if !written.insert(output) {
            return Err(VendorError::RegistryInvalidEntry {
                name: name.to_owned(),
                reason: format!(
                    "target '{host}' would write '{output}' twice, so one file would replace the \
                     other"
                ),
            });
        }
    }
    Ok(())
}

/// One asset a host asks for, with what to take out of it and what to call the result.
struct Wanted {
    asset: String,
    member: Option<Member>,
    named: Option<String>,
}

/// An asset the entry names outright, which needs no placeholder expanding.
///
/// `as` falls back to the program's, so a shared name need not be repeated per host.
fn spelled_out(explicit: &Explicit, program: &Program) -> Wanted {
    Wanted {
        asset: explicit.asset.clone(),
        member: explicit.member.clone(),
        named: explicit.output.clone().or_else(|| program.output.clone()),
    }
}

/// Resolves a program that vendors a file from the repository rather than a release.
///
/// Platform-independent by nature, so there is nothing to expand and no target to choose.
fn repository_file(name: &str, program: &Program, path: &str) -> Result<Entry> {
    let files = if let Some(output) = program.output.as_ref() {
        let output = output_name(name, output)?;
        let mut mapped = IndexMap::new();
        mapped.insert(path.to_owned(), FileTarget::Rename(output));
        FileEntry::Mapped(mapped)
    } else {
        // Saved under its own basename, which is what a bare string means in a config.
        output_name(name, path)?;
        FileEntry::Simple(path.to_owned())
    };
    Ok(entry(name, program, vec![files]))
}

/// Substitutes the host-dependent placeholders, leaving the config's own alone.
fn expand(pattern: &str, triple: &str, host: &str) -> String {
    pattern
        .replace("{target}", triple)
        .replace("{ext}", archive_extension(host))
        .replace("{exe}", executable_suffix(host))
}

/// Substitutes the host-dependent placeholders in every path a member names.
fn expand_member(member: &Member, triple: &str, host: &str) -> Member {
    match member {
        Member::One(path) => Member::One(expand(path, triple, host)),
        Member::Many(paths) => Member::Many(
            paths
                .iter()
                .map(|path| expand(path, triple, host))
                .collect(),
        ),
        Member::Mapped(paths) => Member::Mapped(
            paths
                .iter()
                .map(|(input, output)| (expand(input, triple, host), expand(output, triple, host)))
                .collect(),
        ),
    }
}

/// The members to take out of an asset, as input->output pairs.
///
/// The forms name their outputs differently, because they mean different things. One member is
/// *the executable*, so it lands under its basename and `as` may rename it - a member nested in
/// the archive's own versioned directory would otherwise recreate that directory inside the vendor
/// folder. A list is *a layout*, so each path is written out as it stands: `herdr.exe` looks for
/// `conpty/x64/OpenConsole.exe` beside it, and flattening would collide that with the `arm64`
/// build of the same name. A map is the same layout with the destinations spelled out, for an
/// archive that buries what you want: `x64/programz.exe` under the name `program.exe`.
///
/// # Errors
///
/// Returns [`VendorError::RegistryInvalidEntry`] when nothing is named, when more than one file is
/// named beside an `as` that could only rename one of them, and for any path in or out that would
/// reach beyond the directory it belongs in.
fn extraction(
    name: &str,
    member: &Member,
    named: Option<&String>,
) -> Result<IndexMap<String, String>> {
    let refuse = |reason: String| VendorError::RegistryInvalidEntry {
        name: name.to_owned(),
        reason,
    };

    let inputs = member.inputs();
    if inputs.is_empty() {
        return Err(refuse(
            "'member' names no file to take out of the asset".to_owned(),
        ));
    }
    if !member.is_single()
        && let Some(named) = named
    {
        return Err(refuse(format!(
            "'member' names {} files, each landing under its own name, so there is no single file \
             for 'as' to rename to '{named}'",
            inputs.len()
        )));
    }

    // Both sides are *normalised*, not merely checked. The input is joined onto the directory the
    // archive was unpacked into, and `\` is a separator only on Windows - so a member written
    // `conpty\x64\OpenConsole.exe` would be looked for under that whole string as a single file
    // name on Unix, and never found. Normalising going in is also what keeps a `..` out of that
    // directory, which would otherwise move a file from outside it into the dependency's folder.
    let pairs: Vec<(String, String)> = match member {
        // One folder or pattern lands at the root, which drops the archive's versioned folder.
        Member::One(path) if is_member_selection(path) => {
            if let Some(named) = named {
                return Err(refuse(format!(
                    "'member' names the files of '{path}', so there is no single file for 'as' \
                     to rename to '{named}'"
                )));
            }
            vec![(selection_input(name, path)?, "./".to_owned())]
        }
        // One member is the executable: its own path going in, its basename coming out.
        Member::One(path) => vec![(
            member_path(name, path)?,
            output_name(name, named.unwrap_or(path))?,
        )],
        // A list is its own destination; a map says where each file goes instead.
        Member::Many(paths) => paths
            .iter()
            .map(|path| {
                if is_member_selection(path) {
                    let input = selection_input(name, path)?;
                    let output = selection_base(&input);
                    Ok((input, output))
                } else {
                    member_path(name, path).map(|path| (path.clone(), path))
                }
            })
            .collect::<Result<_>>()?,
        Member::Mapped(paths) => paths
            .iter()
            .map(|(input, output)| {
                if !is_member_selection(input) {
                    return Ok((member_path(name, input)?, member_path(name, output)?));
                }
                if !(output.ends_with('/') || output == ".") {
                    return Err(refuse(format!(
                        "'{input}' names several files, so its output '{output}' must be a \
                         folder ending in '/'"
                    )));
                }
                Ok((selection_input(name, input)?, selection_path(name, output)?))
            })
            .collect::<Result<_>>()?,
    };

    // Normalising can turn two spellings into one key, which would quietly drop whatever the first
    // of them asked for.
    let mut members = IndexMap::new();
    for (input, output) in pairs {
        if members.insert(input.clone(), output).is_some() {
            return Err(refuse(format!(
                "'member' names '{input}' twice, under two spellings of the same path"
            )));
        }
    }
    Ok(members)
}

/// The relative path a listed member is written to, which is the member's own.
///
/// The trust check [`output_name`] makes, without the flattening. Spelling is normalised the way
/// the rest of the tool reads archive members - `./bin/tool`, `/bin/tool` and `bin//tool` all mean
/// `bin/tool`, none of which changes where anything lands. What is refused is what could reach
/// outside the directory the path belongs in: a `..` segment, which `join_normalized` resolves
/// against that directory rather than ignoring, and a drive letter, which it cannot meaningfully
/// join onto anything.
///
/// Note the scope. This says where a file goes *within* the dependency's folder; which folder that
/// is remains the config's business, and an absolute `vendorFolder` there still puts the whole
/// dependency wherever you like.
fn member_path(name: &str, member: &str) -> Result<String> {
    crate::fsx::safe_relative(member).ok_or_else(|| VendorError::RegistryInvalidEntry {
        name: name.to_owned(),
        reason: format!("'{member}' is not a plain relative path"),
    })
}

/// A folder or pattern member, checked like [`member_path`].
///
/// A folder keeps its trailing `/`, which is what marks it a folder. The archive root, written
/// `./` or `.`, stays `./`.
fn selection_path(name: &str, path: &str) -> Result<String> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if matches!(trimmed, "" | ".") {
        return Ok("./".to_owned());
    }
    let checked = member_path(name, trimmed)?;
    Ok(if trimmed.len() < path.len() {
        format!("{checked}/")
    } else {
        checked
    })
}

/// A folder or pattern to take out of an archive. The root, `./`, takes everything, as `**`.
fn selection_input(name: &str, path: &str) -> Result<String> {
    let checked = selection_path(name, path)?;
    Ok(if checked == "./" {
        "**".to_owned()
    } else {
        checked
    })
}

/// Where a listed folder or pattern lands, so each file keeps its path from the archive root.
///
/// A folder lands under its own path. A pattern lands under the folders before its first
/// wildcard, because the files it selects keep their paths below those folders.
fn selection_base(input: &str) -> String {
    if !input.contains(['*', '?']) {
        return input.to_owned();
    }
    let literal = &input[..input.find(['*', '?']).unwrap_or(input.len())];
    literal
        .rfind('/')
        .map_or_else(|| "./".to_owned(), |slash| literal[..=slash].to_owned())
}

/// The name the extracted member is written under: its basename.
///
/// Also the trust check. A registry says what to fetch, never where it goes, so an output that is
/// absolute, empty, or climbing out of the folder is refused rather than normalised.
fn output_name(name: &str, member: &str) -> Result<String> {
    let refuse = |reason: &str| VendorError::RegistryInvalidEntry {
        name: name.to_owned(),
        reason: reason.to_owned(),
    };

    let basename = member
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .ok_or_else(|| refuse("the member names no file"))?;
    if basename == ".." || basename == "." {
        return Err(refuse("the member names no file"));
    }
    // Belt and braces: `join_normalized` already keeps writes inside the folder, but a registry
    // entry should never even look like it is trying to leave.
    // Checked expanded, since `{version:<joiner>}` holds a colon of its own.
    if replace_version(basename, "1.0.0").contains(':')
        || basename.starts_with('/')
        || basename.starts_with('\\')
    {
        return Err(refuse(&format!("'{basename}' is not a plain file name")));
    }
    // `{url}` and `{release}` never expand in an output name, so a bare `{url}` asset needs `as`.
    if basename.contains("{url}") || basename.contains("{release}") {
        return Err(refuse(&format!(
            "'{basename}' is not a file name, so the asset needs an 'as' name"
        )));
    }
    Ok(basename.to_owned())
}

#[cfg(test)]
mod tests;
