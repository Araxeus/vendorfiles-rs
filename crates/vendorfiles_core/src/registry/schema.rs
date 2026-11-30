//! The registry file's wire format.
//!
//! Both structs refuse unknown fields. A registry that grows a key this build does not understand
//! is then a loud error rather than something silently ignored - which matters because the file is
//! remote data that decides what gets downloaded. The cost is that adding a field means bumping
//! [`SUPPORTED_VERSION`], and that is the right way round for a trust boundary.
//!
//! Where files land is the config's business. The one exception is `vendorFolder` under the
//! home folder, for files that only work in one place, like an agent skill. See
//! [`Program::vendor_folder`].

use std::borrow::Cow;

use indexmap::IndexMap;
use serde::Deserialize;

use crate::template::browsable_url;

/// The newest schema version this build understands.
///
/// Version 2 added `description`. Version 3 added URL programs, `installer`, `bin`, folder
/// members and `vendorFolder`. Older files are
/// still read, since each is a subset.
pub const SUPPORTED_VERSION: u32 = 3;

/// The whole file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    /// Bumped whenever an entry gains a field, so an older binary can say so plainly.
    pub version: u32,
    /// Programs by canonical name, which is also the config key `add` writes.
    #[serde(default)]
    pub programs: IndexMap<String, Program>,
}

/// The variants a program ships: any name its release holds, each in the flavors listed.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Variants {
    /// A variant to show in messages, like `JetBrainsMono`.
    pub example: String,
    /// What each flavor name fills `{flavor}` with. The empty name is the one a bare variant
    /// takes. Without any, `{flavor}` is empty.
    #[serde(default)]
    pub flavors: IndexMap<String, String>,
}

/// One installable program.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Program {
    /// Other names that resolve here.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// One line on what the program does, which `vendor search` matches and prints.
    #[serde(default)]
    pub description: Option<String>,
    /// The GitHub repository releases come from. A program not on GitHub sets `url` instead.
    #[serde(default)]
    pub repository: Option<String>,
    /// Where a program that is not on GitHub downloads from. Its assets reference it as `{url}`.
    #[serde(default)]
    pub url: Option<String>,
    /// For a program that ships many variants from one release, like one archive per font.
    /// `vendor add name:variant/flavor` fills `{variant}` and `{flavor}` in its files.
    #[serde(default)]
    pub variants: Option<Variants>,
    /// Where the latest version of a `url` program comes from: a page or a `.git` repository,
    /// and how to read the version out of a page.
    #[serde(default)]
    pub latest: Option<crate::model::Latest>,
    /// Which tags count, for repositories that publish more than one train of releases.
    ///
    /// `bitwarden/sdk` tags `bws-v2.1.0` alongside `rust-v2.1.0` and `python-v2.1.0`, so without
    /// this the newest release is one with no assets at all.
    #[serde(rename = "releaseRegex", default)]
    pub release_regex: Option<String>,
    /// A path in the repository, for something that is not a release asset at all.
    ///
    /// Mutually exclusive with `asset`/`targets`: a repository file is the same on every platform.
    #[serde(default)]
    pub path: Option<String>,
    /// Track that file by commit rather than by tag.
    #[serde(rename = "hashVersionFile", default)]
    pub hash_version_file: Option<bool>,
    /// The asset pattern shared by every target, for projects that name assets by target triple.
    #[serde(default)]
    pub asset: Option<String>,
    /// The path inside that asset, shared by every target.
    ///
    /// Omitted when the asset *is* the executable - plenty of projects publish a bare binary
    /// rather than an archive.
    #[serde(default)]
    pub member: Option<Member>,
    /// The name to save it under, when the basename is not what you want to type.
    ///
    /// `ox-macos` and `shfmt_v3.13.1_linux_amd64` are assets; `ox` and `shfmt` are commands.
    #[serde(rename = "as", default)]
    pub output: Option<String>,
    /// What to fetch per host, keyed `{os}-{arch}`. Absent for a repository file.
    #[serde(default)]
    pub targets: IndexMap<String, Target>,
    /// Run the one downloaded file as an installer rather than keep it, on Windows hosts.
    #[serde(default)]
    pub install: Option<crate::installer::InstallKey>,
    /// Menu shortcuts to the program, as the config's `shortcut` takes them.
    #[serde(default)]
    pub shortcut: Option<serde_json::Value>,
    /// For a program that needs its whole tree: the files inside it to expose as commands. The
    /// tree then lands in `libexec/<name>/` instead of the top of the dependency folder.
    #[serde(default)]
    pub bin: Vec<String>,
    /// Where the files land, for files that work in one place only, like an agent skill in
    /// `~/.claude/skills/`. It must sit under the home folder (`~/`), so an entry can't write
    /// into system folders, and the config `vendor add` writes shows it.
    #[serde(rename = "vendorFolder", default)]
    pub vendor_folder: Option<String>,
}

impl Program {
    /// Where the program lives: its repository, or the site of its `url`.
    #[must_use]
    pub fn link(&self) -> Cow<'_, str> {
        browsable_url(
            self.repository
                .as_deref()
                .or(self.url.as_deref())
                .unwrap_or_default(),
        )
    }

    /// Whether adding it runs an installer rather than keeping files.
    #[must_use]
    pub fn is_installer(&self) -> bool {
        self.install
            .as_ref()
            .and_then(crate::installer::InstallKey::options)
            .is_some()
    }

    /// The commands `host` exposes: its own target's `bin`, or the program's.
    #[must_use]
    pub fn bin_for(&self, host: &str) -> &[String] {
        let own = match self.targets.get(host) {
            Some(Target::Explicit(explicit)) => explicit.bin.as_deref(),
            Some(Target::Several(several)) => several.iter().find_map(|one| one.bin.as_deref()),
            _ => None,
        };
        own.unwrap_or(&self.bin)
    }

    /// What in it needs registry `version: 3`, which builds before 3.0 refuse to read, if
    /// anything does.
    #[must_use]
    pub fn needs_version_3(&self) -> Option<&'static str> {
        let explicit = self.targets.values().flat_map(|target| match target {
            Target::Explicit(one) => std::slice::from_ref(one),
            Target::Several(several) => several.as_slice(),
            Target::Triple(_) => &[],
        });
        let members = std::iter::once(self.member.as_ref())
            .chain(explicit.clone().map(|one| one.member.as_ref()))
            .flatten();
        if self.url.is_some() {
            Some("downloads from a url")
        } else if self.variants.is_some() {
            Some("installs variants")
        } else if self.shortcut.is_some() {
            Some("makes shortcuts")
        } else if self
            .install
            .as_ref()
            .is_some_and(crate::installer::InstallKey::is_font)
        {
            Some("installs fonts")
        } else if self.install.is_some() {
            Some("runs an installer")
        } else if !self.bin.is_empty() || explicit.clone().any(|one| one.bin.is_some()) {
            Some("links commands with bin")
        } else if self.vendor_folder.is_some() {
            Some("chooses its folder with vendorFolder")
        } else if members
            .flat_map(Member::inputs)
            .any(|input| crate::selection::is_member_selection(input))
        {
            Some("takes a folder or pattern out of an archive")
        } else {
            None
        }
    }

    /// Whether adding it on `host` runs an installer. Installers run on Windows only.
    #[must_use]
    pub fn is_installer_on(&self, host: &str) -> bool {
        self.is_installer() && host.starts_with("windows")
    }

    /// Whether it can be installed on `host`. A repository file is the same everywhere.
    #[must_use]
    pub fn covers(&self, host: &str) -> bool {
        self.path.is_some() || self.targets.contains_key(host)
    }
}

/// What to take out of an asset: one path, the several a program needs together, or those
/// several under names of your choosing.
///
/// One path is the ordinary case, and its basename is the file that lands. The other two are for
/// an archive whose executable cannot run alone - `herdr.exe` loads the `conpty/` directory
/// shipped beside it. A list writes every path out as it stands, directories and all; a map does
/// the same but says where each one goes, which is how `x64/programz.exe` becomes `program.exe`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Member {
    /// `member: "fd-v{version}-{target}/fd{exe}"`.
    One(String),
    /// `member: [herdr.exe, conpty/conpty.dll, …]`.
    Many(Vec<String>),
    /// `member: { x64/programz.exe: program.exe, data.bin: data.bin }`.
    Mapped(IndexMap<String, String>),
}

impl Member {
    /// The paths inside the asset it names, in order, whichever form was written.
    #[must_use]
    pub fn inputs(&self) -> Vec<&String> {
        match self {
            Self::One(path) => vec![path],
            Self::Many(paths) => paths.iter().collect(),
            Self::Mapped(paths) => paths.keys().collect(),
        }
    }

    /// Whether it names the one file that *is* the program, which is what decides how the output
    /// is named: alone it lands under its basename, and `as` may rename it.
    #[must_use]
    pub const fn is_single(&self) -> bool {
        matches!(self, Self::One(_))
    }
}

/// What one host gets.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Target {
    /// The target triple to substitute into the program's shared `asset` and `member`.
    Triple(String),
    /// A spelled-out asset, for projects whose names follow no pattern.
    Explicit(Explicit),
    /// Several of them, for a release that splits what one host needs across more than one asset
    /// - an archive holding the program, say, beside a loose file it reads.
    Several(Vec<Explicit>),
}

/// One host's asset, named outright.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Explicit {
    /// The release asset, including the `{release}/` prefix, or a URL for a `url` program.
    pub asset: String,
    /// The path to the executable inside it, or omitted when the asset is the executable.
    #[serde(default)]
    pub member: Option<Member>,
    /// The name to save it under; defaults to the basename of whichever of the two is used.
    #[serde(rename = "as", default)]
    pub output: Option<String>,
    /// This host's commands, for a tree whose layout differs from the program's `bin`.
    #[serde(default)]
    pub bin: Option<Vec<String>>,
}

#[cfg(test)]
mod tests;
