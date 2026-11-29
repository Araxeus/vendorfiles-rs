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
                        FileTarget::ExtractMap(extraction(name, &member, named.as_ref())?)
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
    let refuse = || VendorError::RegistryInvalidEntry {
        name: name.to_owned(),
        reason: format!("'{member}' is not a plain relative path"),
    };

    let mut segments = Vec::new();
    for segment in member.split(['/', '\\']) {
        match segment {
            // A leading, doubled or trailing separator, or a `.`: nothing to add.
            "" | "." => {}
            ".." => return Err(refuse()),
            _ if segment.contains(':') => return Err(refuse()),
            _ => segments.push(segment),
        }
    }
    if segments.is_empty() {
        return Err(refuse());
    }
    Ok(segments.join("/"))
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
mod tests {
    // `{target}`, `{ext}` and `{release}` are registry placeholders, read by our own
    // expander rather than by `format!`.
    #![expect(clippy::literal_string_with_formatting_args, reason = "placeholders")]

    use super::{Entry, for_host, host, member_path, output_name};
    use crate::model::{FileEntry, FileTarget};
    use crate::registry::schema::{Document, Program};

    fn program(yaml: &str) -> Document {
        serde_yaml_ng::from_str(yaml).expect("valid registry")
    }

    fn one_program(yaml: &str) -> Program {
        serde_yaml_ng::from_str(yaml).expect("a valid program")
    }

    const URL_PROGRAM: &str = r#"
url: https://x.io/dl/v{version}
latest: { url: https://x.io/latest, regex: 'v(\d+\.\d+\.\d+)' }
asset: "{url}/tool-{target}{ext}"
member: "tool{exe}"
targets:
  windows-x86_64: x86_64-pc-windows-msvc
  linux-x86_64: x86_64-unknown-linux-gnu
"#;

    #[test]
    fn an_installer_program_downloads_exactly_one_file() {
        let program = one_program(
            r#"
repository: https://github.com/a/b
install: { type: inno, scope: user }
targets:
  windows-x86_64: { asset: "{release}/setup-{version}.exe" }
  windows-aarch64:
    - { asset: "{release}/setup-arm64.exe" }
    - { asset: "{release}/LICENSE" }
"#,
        );
        let entry = for_host("app", &program, "windows-x86_64").unwrap();
        let options = entry
            .install
            .as_ref()
            .and_then(crate::installer::InstallKey::options)
            .unwrap();
        assert_eq!(options.kind, Some(crate::installer::InstallerKind::Inno));
        assert_eq!(options.scope, Some(crate::installer::Scope::User));

        let error = for_host("app", &program, "windows-aarch64").unwrap_err();
        assert!(
            error.to_string().contains(
                "an installer runs one downloaded file, but target 'windows-aarch64' names 2"
            ),
            "{error}"
        );
    }

    #[test]
    fn a_url_program_resolves_to_a_url_entry() {
        let entry = for_host("tool", &one_program(URL_PROGRAM), "linux-x86_64").unwrap();
        assert_eq!(entry.repository, None);
        assert_eq!(entry.url.as_deref(), Some("https://x.io/dl/v{version}"));
        assert_eq!(
            entry.latest.and_then(|latest| latest.url).as_deref(),
            Some("https://x.io/latest")
        );
        let FileEntry::Mapped(files) = &entry.files[0] else {
            panic!("{:?}", entry.files)
        };
        assert!(
            files.contains_key("{url}/tool-x86_64-unknown-linux-gnu.tar.gz"),
            "{files:?}"
        );
    }

    #[test]
    fn a_url_program_refuses_repository_only_keys() {
        for (extra, reason) in [
            (
                "repository: https://github.com/a/b\n",
                "sets both 'repository' and 'url'",
            ),
            (
                "releaseRegex: '^v'\n",
                "'releaseRegex' only applies to a 'repository' program",
            ),
            (
                "hashVersionFile: true\n",
                "'hashVersionFile' only applies to a 'repository' program",
            ),
        ] {
            let yaml = format!("{URL_PROGRAM}{extra}");
            let error = for_host("tool", &one_program(&yaml), "linux-x86_64").unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
        }
        let release =
            URL_PROGRAM.replace(r#""{url}/tool-{target}{ext}""#, r#""{release}/tool{ext}""#);
        let error = for_host("tool", &one_program(&release), "linux-x86_64").unwrap_err();
        assert!(error.to_string().contains("is not a URL"), "{error}");
    }

    #[test]
    fn a_bare_url_asset_needs_an_as_name() {
        let yaml = "url: https://x.io/tool\ntargets:\n  linux-x86_64: { asset: \"{url}\" }\n";
        let error = for_host("tool", &one_program(yaml), "linux-x86_64").unwrap_err();
        assert!(error.to_string().contains("'as'"), "{error}");
    }

    #[test]
    fn a_program_needs_a_source() {
        let error = for_host("tool", &one_program("targets: {}\n"), "linux-x86_64").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("needs a 'repository' or a 'url'"),
            "{error}"
        );
    }

    const FD: &str = r#"
version: 1
programs:
  fd:
    repository: https://github.com/sharkdp/fd
    asset: "{release}/fd-v{version}-{target}{ext}"
    member: "fd-v{version}-{target}/fd{exe}"
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
      macos-aarch64: aarch64-apple-darwin
      linux-x86_64: x86_64-unknown-linux-gnu
"#;

    /// The single asset and its one member, for readable assertions.
    fn only(entry: &Entry) -> (String, String, String) {
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected one mapped entry");
        };
        let (asset, target) = files.iter().next().expect("one asset");
        let FileTarget::ExtractMap(members) = target else {
            panic!("expected an extraction map, found {target:?}");
        };
        let (member, output) = members.iter().next().expect("one member");
        (asset.clone(), member.clone(), output.clone())
    }

    /// Every input->output pair of a single-asset entry, in order.
    fn extracted(entry: &Entry) -> Vec<(String, String)> {
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected one mapped entry");
        };
        let (_, target) = files.iter().next().expect("one asset");
        let FileTarget::ExtractMap(members) = target else {
            panic!("expected an extraction map, found {target:?}");
        };
        members
            .iter()
            .map(|(input, output)| (input.clone(), output.clone()))
            .collect()
    }

    #[test]
    fn the_host_key_is_what_the_compiler_reports() {
        assert_eq!(
            host(),
            format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
        );
    }

    #[test]
    fn every_target_expands_to_its_own_asset() {
        let document = program(FD);
        let fd = &document.programs["fd"];

        // Windows: a zip, an `.exe`, and the archive's own directory in the member path.
        let entry = for_host("fd", fd, "windows-x86_64").unwrap();
        let (asset, member, output) = only(&entry);
        assert_eq!(asset, "{release}/fd-v{version}-x86_64-pc-windows-msvc.zip");
        assert_eq!(member, "fd-v{version}-x86_64-pc-windows-msvc/fd.exe");
        assert_eq!(output, "fd.exe");

        // macOS on Apple Silicon: a tarball and no suffix.
        let entry = for_host("fd", fd, "macos-aarch64").unwrap();
        let (asset, member, output) = only(&entry);
        assert_eq!(asset, "{release}/fd-v{version}-aarch64-apple-darwin.tar.gz");
        assert_eq!(member, "fd-v{version}-aarch64-apple-darwin/fd");
        assert_eq!(output, "fd");

        let entry = for_host("fd", fd, "linux-x86_64").unwrap();
        let (asset, _, output) = only(&entry);
        assert_eq!(
            asset,
            "{release}/fd-v{version}-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(output, "fd");
    }

    #[test]
    fn the_config_placeholders_survive_untouched() {
        // `{version}` has to stay symbolic or the entry would only ever install one release.
        let document = program(FD);
        let entry = for_host("fd", &document.programs["fd"], "linux-x86_64").unwrap();
        let (asset, member, _) = only(&entry);
        assert!(asset.starts_with("{release}/"), "{asset}");
        assert!(asset.contains("{version}"), "{asset}");
        assert!(member.contains("{version}"), "{member}");
    }

    #[test]
    fn a_version_joiner_is_a_plain_file_name() {
        let document = program(
            r#"
version: 3
programs:
  sevenzip:
    repository: https://github.com/ip7z/7zip
    targets:
      windows-x86_64:
        asset: "{release}/7z{version:}-x64.exe"
"#,
        );
        let entry = for_host("sevenzip", &document.programs["sevenzip"], "windows-x86_64").unwrap();
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected one mapped entry");
        };
        assert_eq!(
            files.values().next(),
            Some(&FileTarget::Rename("7z{version:}-x64.exe".to_owned()))
        );
    }

    #[test]
    fn the_explicit_form_needs_no_shared_patterns() {
        let document = program(
            r#"
version: 1
programs:
  fzf:
    repository: https://github.com/junegunn/fzf
    targets:
      windows-x86_64:
        asset: "{release}/fzf-{version}-windows_amd64.zip"
        member: "fzf.exe"
"#,
        );
        let entry = for_host("fzf", &document.programs["fzf"], "windows-x86_64").unwrap();
        let (asset, member, output) = only(&entry);
        assert_eq!(asset, "{release}/fzf-{version}-windows_amd64.zip");
        assert_eq!(member, "fzf.exe");
        assert_eq!(output, "fzf.exe");
    }

    #[test]
    fn an_asset_with_no_member_is_downloaded_as_it_stands() {
        // Plenty of projects publish a bare binary rather than an archive.
        let document = program(
            r"
version: 1
programs:
  ox:
    repository: https://github.com/curlpipe/ox
    targets:
      windows-x86_64:
        asset: '{release}/ox.exe'
      macos-x86_64:
        asset: '{release}/ox-macos'
        as: ox
",
        );
        let ox = &document.programs["ox"];

        let entry = for_host("ox", ox, "windows-x86_64").unwrap();
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected one mapped entry");
        };
        let (asset, target) = files.iter().next().unwrap();
        assert_eq!(asset, "{release}/ox.exe");
        // A rename, not an extraction: there is no archive to look inside.
        assert_eq!(target, &FileTarget::Rename("ox.exe".to_owned()));

        // `as` renames an asset whose own name is not the command's.
        let entry = for_host("ox", ox, "macos-x86_64").unwrap();
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected one mapped entry");
        };
        let (asset, target) = files.iter().next().unwrap();
        assert_eq!(asset, "{release}/ox-macos");
        assert_eq!(target, &FileTarget::Rename("ox".to_owned()));
    }

    #[test]
    fn the_output_name_is_expanded_for_the_host_too() {
        // `shfmt` publishes bare binaries whose suffix differs by platform.
        let document = program(
            r"
version: 1
programs:
  shfmt:
    repository: https://github.com/mvdan/sh
    asset: '{release}/shfmt_v{version}_{target}{exe}'
    as: 'shfmt{exe}'
    targets:
      windows-x86_64: windows_amd64
      linux-x86_64: linux_amd64
",
        );
        let shfmt = &document.programs["shfmt"];

        let entry = for_host("shfmt", shfmt, "windows-x86_64").unwrap();
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected one mapped entry");
        };
        let (asset, target) = files.iter().next().unwrap();
        assert_eq!(asset, "{release}/shfmt_v{version}_windows_amd64.exe");
        assert_eq!(target, &FileTarget::Rename("shfmt.exe".to_owned()));

        let entry = for_host("shfmt", shfmt, "linux-x86_64").unwrap();
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected one mapped entry");
        };
        let (asset, target) = files.iter().next().unwrap();
        assert_eq!(asset, "{release}/shfmt_v{version}_linux_amd64");
        assert_eq!(target, &FileTarget::Rename("shfmt".to_owned()));
    }

    #[test]
    fn a_repository_file_needs_no_target() {
        // Not a release at all: the same file on every platform, tracked by commit.
        let document = program(
            r"
version: 1
programs:
  omp-theme:
    repository: https://github.com/JanDeDobbeleer/oh-my-posh
    path: themes/powerlevel10k_rainbow.omp.json
    hashVersionFile: true
",
        );
        let entry = for_host("omp-theme", &document.programs["omp-theme"], "any").unwrap();
        assert_eq!(entry.hash_version_file, Some(true));
        assert_eq!(
            entry.files,
            vec![FileEntry::Simple(
                "themes/powerlevel10k_rainbow.omp.json".to_owned()
            )],
            "a bare path is saved under its own basename"
        );
    }

    #[test]
    fn a_repository_file_can_be_renamed() {
        let document = program(
            r"
version: 1
programs:
  omp-theme:
    repository: https://github.com/JanDeDobbeleer/oh-my-posh
    path: themes/powerlevel10k_rainbow.omp.json
    as: my-prompt.json
",
        );
        let entry = for_host("omp-theme", &document.programs["omp-theme"], "any").unwrap();
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected a mapped entry, found {:?}", entry.files);
        };
        assert_eq!(
            files.get("themes/powerlevel10k_rainbow.omp.json"),
            Some(&FileTarget::Rename("my-prompt.json".to_owned()))
        );
    }

    #[test]
    fn a_path_beside_any_release_field_is_refused() {
        // The two describe different things, and silently ignoring one would be a trap. All three
        // release fields count, not just `targets`.
        for extra in [
            "    asset: '{release}/thing.zip'",
            "    member: 'thing.exe'",
            "    targets:\n      windows-x86_64: x86_64-pc-windows-msvc",
        ] {
            let yaml = format!(
                "version: 1\nprograms:\n  confused:\n    repository: https://github.com/e/c\n    path: some/file.txt\n{extra}\n"
            );
            let document = program(&yaml);
            let error = for_host("confused", &document.programs["confused"], "windows-x86_64")
                .expect_err("must be refused");
            let message = error.to_string();
            assert!(
                message.contains("asset") && message.contains("targets"),
                "for {extra:?}: {message}"
            );
        }
    }

    #[test]
    fn a_path_and_targets_together_are_refused() {
        // They describe two different things; silently preferring one would be a trap.
        let document = program(
            r"
version: 1
programs:
  confused:
    repository: https://github.com/example/confused
    path: some/file.txt
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
",
        );
        let error = for_host("confused", &document.programs["confused"], "windows-x86_64")
            .expect_err("must be refused");
        assert!(error.to_string().contains("targets"), "{error}");
    }

    #[test]
    fn a_release_regex_reaches_the_entry() {
        // Without it, `bitwarden/sdk`'s newest release is one with no assets.
        let document = program(
            r"
version: 1
programs:
  bws:
    repository: https://github.com/bitwarden/sdk
    releaseRegex: '^bws-v\d+\.\d+\.\d+$'
    asset: '{release}/bws-{target}-{version}.zip'
    member: 'bws{exe}'
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
",
        );
        let entry = for_host("bws", &document.programs["bws"], "windows-x86_64").unwrap();
        assert_eq!(
            entry.release_regex.as_deref(),
            Some(r"^bws-v\d+\.\d+\.\d+$")
        );
    }

    #[test]
    fn a_host_the_entry_does_not_cover_is_reported_as_such() {
        let document = program(FD);
        let error = for_host("fd", &document.programs["fd"], "freebsd-x86_64").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("fd"), "{message}");
        assert!(message.contains("freebsd-x86_64"), "{message}");
    }

    #[test]
    fn a_triple_target_without_shared_patterns_is_an_error() {
        let document = program(
            r"
version: 1
programs:
  broken:
    repository: https://github.com/example/broken
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
",
        );
        let error = for_host("broken", &document.programs["broken"], "windows-x86_64").unwrap_err();
        assert!(error.to_string().contains("asset"), "{error}");
    }

    /// An entry whose Windows asset holds a layout rather than a lone executable.
    const HERDR: &str = r#"
version: 1
programs:
  herdr:
    repository: https://github.com/herdrdev/herdr
    targets:
      windows-x86_64:
        asset: "{release}/herdr-windows-x86_64.zip"
        member:
          - herdr.exe
          - conpty/conpty.dll
          - conpty/x64/OpenConsole.exe
          - conpty/arm64/OpenConsole.exe
      linux-x86_64:
        asset: "{release}/herdr-linux-x86_64"
        as: herdr
"#;

    #[test]
    fn a_listed_member_keeps_the_path_it_has_in_the_archive() {
        // `herdr.exe` loads `conpty/` from beside itself, so the directories have to survive -
        // and the two `OpenConsole.exe` builds would collide the moment they did not.
        let document = program(HERDR);
        let entry = for_host("herdr", &document.programs["herdr"], "windows-x86_64").unwrap();
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected one mapped entry");
        };
        let (asset, target) = files.iter().next().expect("one asset");
        assert_eq!(asset, "{release}/herdr-windows-x86_64.zip");
        let FileTarget::ExtractMap(members) = target else {
            panic!("expected an extraction map, found {target:?}");
        };
        assert_eq!(
            members.iter().collect::<Vec<_>>(),
            [
                (&"herdr.exe".to_owned(), &"herdr.exe".to_owned()),
                (
                    &"conpty/conpty.dll".to_owned(),
                    &"conpty/conpty.dll".to_owned()
                ),
                (
                    &"conpty/x64/OpenConsole.exe".to_owned(),
                    &"conpty/x64/OpenConsole.exe".to_owned()
                ),
                (
                    &"conpty/arm64/OpenConsole.exe".to_owned(),
                    &"conpty/arm64/OpenConsole.exe".to_owned()
                ),
            ]
        );

        // The hosts that publish a bare binary are untouched by any of it.
        let entry = for_host("herdr", &document.programs["herdr"], "linux-x86_64").unwrap();
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("expected one mapped entry");
        };
        let (asset, target) = files.iter().next().unwrap();
        assert_eq!(asset, "{release}/herdr-linux-x86_64");
        assert_eq!(target, &FileTarget::Rename("herdr".to_owned()));
    }

    #[test]
    fn every_listed_member_is_expanded_for_the_host() {
        // The compact form substitutes into each path, not only into the first.
        let document = program(
            r#"
version: 1
programs:
  layout:
    repository: https://github.com/example/layout
    asset: "{release}/layout-{target}{ext}"
    member:
      - "layout{exe}"
      - "support/{target}/data.bin"
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
      linux-x86_64: x86_64-unknown-linux-gnu
"#,
        );
        let layout = &document.programs["layout"];

        let entry = for_host("layout", layout, "windows-x86_64").unwrap();
        assert_eq!(
            extracted(&entry),
            [
                ("layout.exe".to_owned(), "layout.exe".to_owned()),
                (
                    "support/x86_64-pc-windows-msvc/data.bin".to_owned(),
                    "support/x86_64-pc-windows-msvc/data.bin".to_owned()
                ),
            ]
        );

        let entry = for_host("layout", layout, "linux-x86_64").unwrap();
        assert_eq!(
            extracted(&entry),
            [
                ("layout".to_owned(), "layout".to_owned()),
                (
                    "support/x86_64-unknown-linux-gnu/data.bin".to_owned(),
                    "support/x86_64-unknown-linux-gnu/data.bin".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn a_member_list_beside_an_as_is_refused() {
        // `as` renames one downloaded file; a list is a layout, and there is no one file to mean.
        for entry in [
            "    asset: '{release}/thing.zip'\n    as: thing\n    member: [thing, extra/data.bin]\n    targets:\n      linux-x86_64: x86_64-unknown-linux-gnu",
            "    targets:\n      linux-x86_64:\n        asset: '{release}/thing.zip'\n        as: thing\n        member: [thing, extra/data.bin]",
        ] {
            let yaml = format!(
                "version: 1\nprograms:\n  thing:\n    repository: https://github.com/e/c\n{entry}\n"
            );
            let document = program(&yaml);
            let error = for_host("thing", &document.programs["thing"], "linux-x86_64")
                .expect_err("must be refused");
            let message = error.to_string();
            assert!(message.contains("'as'"), "for {entry:?}: {message}");
        }
    }

    #[test]
    fn a_member_list_with_nothing_in_it_is_refused() {
        // Silently extracting nothing would leave an "installed" dependency with no files.
        let document = program(
            r"
version: 1
programs:
  empty:
    repository: https://github.com/example/empty
    targets:
      linux-x86_64:
        asset: '{release}/empty.tar.gz'
        member: []
",
        );
        let error =
            for_host("empty", &document.programs["empty"], "linux-x86_64").expect_err("refused");
        assert!(error.to_string().contains("no file"), "{error}");
    }

    #[test]
    fn a_host_can_name_several_assets_and_rename_out_of_one() {
        // The shape a release takes when what one host needs is split up: an archive holding two
        // files, one of them buried and wanting a different name, beside a loose file of its own.
        let document = program(
            r#"
version: 1
programs:
  programz:
    repository: https://github.com/example/programz
    targets:
      windows-x86_64:
        - asset: "{release}/programz-win.zip"
          member:
            x64/programz.exe: program.exe
            data.bin: data.bin
        - asset: "{release}/programz-extra.dll"
"#,
        );
        let entry = for_host("programz", &document.programs["programz"], "windows-x86_64").unwrap();

        // One `files` element per asset, in the order the entry lists them.
        let [FileEntry::Mapped(zip), FileEntry::Mapped(loose)] = entry.files.as_slice() else {
            panic!("expected two mapped entries, found {:?}", entry.files);
        };

        let (asset, target) = zip.iter().next().unwrap();
        assert_eq!(asset, "{release}/programz-win.zip");
        let FileTarget::ExtractMap(members) = target else {
            panic!("expected an extraction map, found {target:?}");
        };
        assert_eq!(
            members.iter().collect::<Vec<_>>(),
            [
                (&"x64/programz.exe".to_owned(), &"program.exe".to_owned()),
                (&"data.bin".to_owned(), &"data.bin".to_owned()),
            ],
            "the map says where each file goes; the subfolder is not carried over"
        );

        let (asset, target) = loose.iter().next().unwrap();
        assert_eq!(asset, "{release}/programz-extra.dll");
        assert_eq!(target, &FileTarget::Rename("programz-extra.dll".to_owned()));
    }

    #[test]
    fn a_member_map_may_send_a_file_into_a_directory_of_its_own() {
        // The counterpart to renaming: a destination that is a path, not just a name.
        let document = program(
            r#"
version: 1
programs:
  nested:
    repository: https://github.com/example/nested
    targets:
      linux-x86_64:
        asset: "{release}/nested.tar.gz"
        member:
          build/nested: nested
          build/share/nested.dat: share/nested.dat
"#,
        );
        let entry = for_host("nested", &document.programs["nested"], "linux-x86_64").unwrap();
        assert_eq!(
            extracted(&entry),
            [
                ("build/nested".to_owned(), "nested".to_owned()),
                (
                    "build/share/nested.dat".to_owned(),
                    "share/nested.dat".to_owned()
                ),
            ]
        );
    }

    fn tree(member: &str) -> crate::error::Result<Entry> {
        let document = program(&format!(
            "version: 3\nprograms:\n  tree:\n    repository: https://github.com/example/tree\n    \
             targets:\n      linux-x86_64:\n        asset: '{{release}}/tree.tar.gz'\n        \
             member: {member}\n"
        ));
        for_host("tree", &document.programs["tree"], "linux-x86_64")
    }

    const TOOLCHAIN: &str = r#"
version: 3
programs:
  go:
    url: https://dl.example/go
    latest: https://example/VERSION
    asset: "{url}/go{version}.{target}"
    member: "go/"
    bin: ["bin/go{exe}", "bin/gofmt{exe}"]
    install: installer
    targets:
      windows-x86_64:
        asset: "{url}/go{version}.windows-amd64.msi"
      linux-x86_64: linux-amd64.tar.gz
"#;

    #[test]
    fn bin_moves_the_tree_into_its_own_folder() {
        let document = program(TOOLCHAIN);
        let entry = for_host("go", &document.programs["go"], "linux-x86_64").unwrap();
        assert_eq!(
            extracted(&entry),
            [("go/".to_owned(), "libexec/go/".to_owned())]
        );
        assert_eq!(entry.bin, ["libexec/go/bin/go", "libexec/go/bin/gofmt"]);
        assert_eq!(entry.install, None, "installers run on Windows only");
    }

    #[test]
    fn a_shortcut_follows_the_tree_and_the_host() {
        let program = one_program(
            r#"
repository: https://github.com/a/editor
asset: "{release}/editor-{target}.zip"
member: "editor/"
bin: ["editor{exe}"]
shortcut: { Editor: "editor{exe}" }
targets:
  windows-x86_64: windows
  linux-x86_64: linux
"#,
        );
        let windows = for_host("editor", &program, "windows-x86_64").unwrap();
        assert_eq!(
            windows.shortcut,
            Some(serde_json::json!({ "Editor": "libexec/editor/editor.exe" }))
        );
        let linux = for_host("editor", &program, "linux-x86_64").unwrap();
        assert_eq!(
            linux.shortcut,
            Some(serde_json::json!({ "Editor": "libexec/editor/editor" }))
        );
    }

    #[test]
    fn a_font_program_installs_fonts_on_every_host() {
        let program = one_program(
            r#"
repository: https://github.com/ryanoasis/nerd-fonts
asset: "{release}/JetBrainsMono.tar.xz"
member: ["JetBrainsMonoNerdFont-*.ttf"]
install: font
targets:
  linux-x86_64: x
  windows-x86_64: x
"#,
        );
        for host in ["linux-x86_64", "windows-x86_64"] {
            let entry = for_host("nerd-font", &program, host).unwrap();
            assert!(
                entry
                    .install
                    .as_ref()
                    .is_some_and(super::InstallKey::is_font),
                "{host}"
            );
        }
        assert_eq!(program.needs_version_3(), Some("installs fonts"));
    }

    #[test]
    fn a_windows_installer_takes_the_place_of_the_tree() {
        let document = program(TOOLCHAIN);
        let entry = for_host("go", &document.programs["go"], "windows-x86_64").unwrap();
        assert!(entry.install.is_some());
        assert_eq!(entry.bin, Vec::<String>::new());
        let [FileEntry::Mapped(files)] = entry.files.as_slice() else {
            panic!("one asset");
        };
        assert_eq!(
            files.values().next(),
            Some(&FileTarget::Rename(
                "go{version}.windows-amd64.msi".to_owned()
            ))
        );
    }

    #[test]
    fn a_bin_entry_is_checked_for_each_host() {
        let refused = |bin: &str| {
            let document = program(&format!(
                "version: 3\nprograms:\n  t:\n    repository: https://github.com/e/t\n    \
                 asset: '{{release}}/t.zip'\n    member: 't/'\n    bin: [{bin}]\n    \
                 targets:\n      windows-x86_64: x\n"
            ));
            for_host("t", &document.programs["t"], "windows-x86_64").expect_err(bin)
        };
        refused("'../t.exe'");
        let error = refused("'a/T.exe', 'b/t.exe'");
        assert!(error.to_string().contains("twice"), "{error}");
    }

    #[test]
    fn a_host_may_name_its_own_commands() {
        let document = program(
            r"
version: 3
programs:
  py:
    repository: https://github.com/e/py
    asset: '{release}/py-{target}.tar.gz'
    member: 'python/'
    bin: [bin/python3]
    targets:
      linux-x86_64: linux
      windows-x86_64:
        asset: '{release}/py-win.tar.gz'
        member: 'python/'
        bin: [python.exe]
",
        );
        let program = &document.programs["py"];
        let linux = for_host("py", program, "linux-x86_64").unwrap();
        assert_eq!(linux.bin, ["libexec/py/bin/python3"]);
        let windows = for_host("py", program, "windows-x86_64").unwrap();
        assert_eq!(windows.bin, ["libexec/py/python.exe"]);
    }

    #[test]
    fn a_folder_of_its_own_must_sit_under_the_home_folder() {
        let entry_with = |folder: &str| {
            let document = program(&format!(
                "version: 3\nprograms:\n  skill:\n    repository: https://github.com/e/s\n    \
                 path: SKILL.md\n    vendorFolder: '{folder}'\n"
            ));
            for_host("skill", &document.programs["skill"], "linux-x86_64")
        };
        let entry = entry_with("~/.claude/skills/skill").unwrap();
        assert_eq!(
            entry.vendor_folder.as_deref(),
            Some("~/.claude/skills/skill")
        );

        for refused in [
            "/usr/local/bin",
            "C:/Windows",
            "~",
            "~/",
            "~/../etc",
            "{vendorFolder}",
        ] {
            let error = entry_with(refused).expect_err(refused);
            assert!(
                error.to_string().contains("home folder"),
                "{refused}: {error}"
            );
        }
    }

    #[test]
    fn a_repository_file_has_no_tree_for_bin() {
        let document = program(
            "version: 3\nprograms:\n  t:\n    repository: https://github.com/e/t\n    \
             path: t.sh\n    bin: [t.sh]\n",
        );
        let error = for_host("t", &document.programs["t"], "linux-x86_64").expect_err("bin");
        assert!(error.to_string().contains("'bin'"), "{error}");
    }

    #[test]
    fn one_folder_member_lands_at_the_root() {
        // The archive's versioned folder drops out, as it does for one file.
        let entry = tree("'tree-{version}/'").unwrap();
        assert_eq!(
            extracted(&entry),
            [("tree-{version}/".to_owned(), "./".to_owned())]
        );
    }

    #[test]
    fn the_archive_root_selects_every_file() {
        for root in ["'./'", "'**'"] {
            let entry = tree(root).unwrap();
            assert_eq!(
                extracted(&entry),
                [("**".to_owned(), "./".to_owned())],
                "{root}"
            );
        }
    }

    #[test]
    fn listed_folders_and_patterns_keep_their_paths() {
        let entry = tree("[bin/tree, share/, 'lib/*.so']").unwrap();
        assert_eq!(
            extracted(&entry),
            [
                ("bin/tree".to_owned(), "bin/tree".to_owned()),
                ("share/".to_owned(), "share/".to_owned()),
                ("lib/*.so".to_owned(), "lib/".to_owned()),
            ]
        );
    }

    #[test]
    fn a_mapped_folder_lands_in_a_folder() {
        let entry = tree("{ 'tree-{version}/': './', 'extra/': 'more/' }").unwrap();
        assert_eq!(
            extracted(&entry),
            [
                ("tree-{version}/".to_owned(), "./".to_owned()),
                ("extra/".to_owned(), "more/".to_owned()),
            ]
        );
        let error = tree("{ 'tree/': tree }").expect_err("a folder cannot become one file");
        assert!(error.to_string().contains("must be a folder"), "{error}");
    }

    #[test]
    fn a_folder_member_is_still_checked_for_escapes() {
        for member in ["'../'", "'a/../../'", "'C:/'", "{ 'tree/': '../' }"] {
            tree(member).expect_err(member);
        }
    }

    #[test]
    fn a_folder_member_beside_an_as_is_refused() {
        let document = program(
            "version: 3\nprograms:\n  tree:\n    repository: https://github.com/example/tree\n    \
             targets:\n      linux-x86_64:\n        asset: '{release}/tree.tar.gz'\n        \
             member: tree/\n        as: tree\n",
        );
        let error = for_host("tree", &document.programs["tree"], "linux-x86_64")
            .expect_err("must be refused");
        assert!(error.to_string().contains("'as'"), "{error}");
    }

    #[test]
    fn every_path_of_a_member_map_is_expanded_for_the_host() {
        // Both sides of the map, so a versioned directory going in can drop out coming back.
        let document = program(
            r#"
version: 1
programs:
  mapped:
    repository: https://github.com/example/mapped
    asset: "{release}/mapped-{target}{ext}"
    member:
      "mapped-{version}-{target}/mapped{exe}": "mapped{exe}"
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
"#,
        );
        let entry = for_host("mapped", &document.programs["mapped"], "windows-x86_64").unwrap();
        assert_eq!(
            extracted(&entry),
            [(
                "mapped-{version}-x86_64-pc-windows-msvc/mapped.exe".to_owned(),
                "mapped.exe".to_owned()
            )],
            "the config placeholder stays symbolic; the host ones do not"
        );
    }

    #[test]
    fn two_assets_of_one_host_may_not_land_on_the_same_file() {
        // A program-level `as` reaches every asset a host names, so two bare ones would both try
        // to be `thing` and the second would quietly win.
        let document = program(
            r#"
version: 1
programs:
  thing:
    repository: https://github.com/example/thing
    as: thing
    targets:
      linux-x86_64:
        - asset: "{release}/thing-core"
        - asset: "{release}/thing-extra"
"#,
        );
        let error = for_host("thing", &document.programs["thing"], "linux-x86_64")
            .expect_err("must be refused");
        let message = error.to_string();
        assert!(
            message.contains("'thing'") && message.contains("twice"),
            "{message}"
        );
    }

    #[test]
    fn two_members_may_not_land_on_the_same_file_either() {
        // The same mistake inside one archive: two inputs, one destination.
        let document = program(
            r#"
version: 1
programs:
  thing:
    repository: https://github.com/example/thing
    targets:
      linux-x86_64:
        asset: "{release}/thing.tar.gz"
        member:
          x64/thing: thing
          arm64/thing: thing
"#,
        );
        let error = for_host("thing", &document.programs["thing"], "linux-x86_64")
            .expect_err("must be refused");
        assert!(error.to_string().contains("twice"), "{error}");
    }

    #[test]
    fn a_host_that_names_no_asset_at_all_is_refused() {
        // An empty list would install nothing while reporting success.
        let document = program(
            r"
version: 1
programs:
  nothing:
    repository: https://github.com/example/nothing
    targets:
      linux-x86_64: []
",
        );
        let error = for_host("nothing", &document.programs["nothing"], "linux-x86_64")
            .expect_err("must be refused");
        assert!(error.to_string().contains("no asset"), "{error}");
    }

    #[test]
    fn a_member_is_stored_the_way_the_archive_holds_it() {
        // `\` is a separator on Windows and an ordinary character everywhere else, so a member
        // written that way has to be normalised *into* the map, not merely validated - otherwise
        // installing on Unix looks for one file called `bin\tool` and never finds it.
        let document = program(
            r#"
version: 1
programs:
  winsep:
    repository: https://github.com/example/winsep
    targets:
      linux-x86_64:
        asset: "{release}/winsep.tar.gz"
        member:
          - "bin\\tool"
          - "./share//winsep.dat"
      macos-x86_64:
        asset: "{release}/winsep.tar.gz"
        member: "bin\\tool"
"#,
        );
        let winsep = &document.programs["winsep"];

        let entry = for_host("winsep", winsep, "linux-x86_64").unwrap();
        assert_eq!(
            extracted(&entry),
            [
                ("bin/tool".to_owned(), "bin/tool".to_owned()),
                ("share/winsep.dat".to_owned(), "share/winsep.dat".to_owned()),
            ]
        );

        // The lone-member form too: its key is the archive's spelling, its output the basename.
        let entry = for_host("winsep", winsep, "macos-x86_64").unwrap();
        assert_eq!(
            extracted(&entry),
            [("bin/tool".to_owned(), "tool".to_owned())]
        );
    }

    #[test]
    fn two_spellings_of_one_member_are_refused() {
        // Textually distinct, so the schema's `uniqueItems` lets them through; the same file once
        // normalised, so the second would silently replace the first in the map.
        for member in [
            "        member: [bin/tool, bin//tool]",
            "        member:\n          bin/tool: a\n          ./bin/tool: b",
        ] {
            let document = program(&format!(
                "version: 1\nprograms:\n  twice:\n    repository: https://github.com/e/c\n    targets:\n      linux-x86_64:\n        asset: '{{release}}/twice.tar.gz'\n{member}\n"
            ));
            let error = for_host("twice", &document.programs["twice"], "linux-x86_64")
                .expect_err("must be refused");
            assert!(error.to_string().contains("twice"), "{member:?}: {error}");
        }
    }

    #[test]
    fn a_member_map_beside_an_as_is_refused() {
        // Same reason as the list: `as` renames one downloaded file, and a map already says where
        // every file goes.
        let document = program(
            r"
version: 1
programs:
  thing:
    repository: https://github.com/example/thing
    targets:
      linux-x86_64:
        asset: '{release}/thing.tar.gz'
        as: thing
        member:
          bin/thingz: thing
          share/thing.dat: thing.dat
",
        );
        let error = for_host("thing", &document.programs["thing"], "linux-x86_64")
            .expect_err("must be refused");
        assert!(error.to_string().contains("'as'"), "{error}");
    }

    #[test]
    fn a_member_map_with_nothing_in_it_is_refused() {
        let document = program(
            r"
version: 1
programs:
  empty:
    repository: https://github.com/example/empty
    targets:
      linux-x86_64:
        asset: '{release}/empty.tar.gz'
        member: {}
",
        );
        let error =
            for_host("empty", &document.programs["empty"], "linux-x86_64").expect_err("refused");
        assert!(error.to_string().contains("no file"), "{error}");
    }

    #[test]
    fn a_member_reaching_out_of_the_archive_is_refused_going_in_as_well_as_out() {
        // The input is joined onto the directory the archive was unpacked into, so a climbing path
        // there would move a file from outside it into the vendor folder. Both sides are checked.
        for (what, yaml) in [
            (
                "an input that climbs",
                "        member:\n          ../../../secret: secret",
            ),
            (
                "an output that climbs",
                "        member:\n          bin/tool: ../../tool",
            ),
            ("a list whose input climbs", "        member: [../secret]"),
            (
                "a lone member that climbs",
                "        member: ../../../secret",
            ),
        ] {
            let document = program(&format!(
                "version: 1\nprograms:\n  sneaky:\n    repository: https://github.com/e/c\n    targets:\n      linux-x86_64:\n        asset: '{{release}}/sneaky.tar.gz'\n{yaml}\n"
            ));
            let error = for_host("sneaky", &document.programs["sneaky"], "linux-x86_64")
                .expect_err("must be refused");
            assert!(
                error.to_string().contains("plain relative path")
                    || error.to_string().contains("not a plain file name"),
                "{what}: {error}"
            );
        }
    }

    #[test]
    fn a_listed_member_that_would_leave_the_vendor_folder_is_refused() {
        // `join_normalized` resolves `..` against the folder rather than ignoring it, so a
        // climbing segment escapes; a drive letter it cannot join onto anything at all.
        for bad in [
            "../outside",
            "conpty/../../outside",
            "C:/Windows/System32/evil.dll",
            "",
            ".",
            "/",
        ] {
            assert!(member_path("x", bad).is_err(), "{bad:?} must be refused");
        }
        // Everything else is normalised rather than refused, because none of it changes where the
        // file lands - the same spellings the members gate already treats as equivalent.
        for (written, meant) in [
            ("herdr.exe", "herdr.exe"),
            ("conpty/x64/OpenConsole.exe", "conpty/x64/OpenConsole.exe"),
            ("conpty\\x64\\OpenConsole.exe", "conpty/x64/OpenConsole.exe"),
            ("./bin/tool", "bin/tool"),
            ("/bin/tool", "bin/tool"),
            ("bin//tool", "bin/tool"),
            ("conpty/", "conpty"),
        ] {
            assert_eq!(member_path("x", written).unwrap(), meant, "{written:?}");
        }
    }

    #[test]
    fn where_a_dependency_lands_is_still_the_config_s_business() {
        // The registry names files within the dependency's folder and nothing more. Which folder
        // that is - `vendorFolder`, relative or absolute - is chosen by the config, which is why
        // there is no such key here and why these rules cannot stop anyone installing anywhere.
        let document = program(HERDR);
        let entry = for_host("herdr", &document.programs["herdr"], "windows-x86_64").unwrap();
        for (_, output) in extracted(&entry) {
            assert!(
                !std::path::Path::new(&output).has_root(),
                "{output} should be relative to whatever folder the config picks"
            );
        }
    }

    #[test]
    fn an_output_that_would_leave_the_vendor_folder_is_refused() {
        // A registry may say what to fetch, never where it lands.
        assert!(output_name("x", "some/dir/../..").is_err());
        assert!(output_name("x", "").is_err());
        assert!(output_name("x", "dir/").is_err());
        assert!(output_name("x", "C:\\Windows\\System32\\evil.dll:").is_err());
        // A nested member is fine; only its basename is written.
        assert_eq!(output_name("x", "a/b/c/tool").unwrap(), "tool");
    }
}
