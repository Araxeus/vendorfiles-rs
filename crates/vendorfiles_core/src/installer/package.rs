//! Linux packages installed through the system's package manager: a `.deb` through apt, an
//! `.rpm` through dnf or zypper.
//!
//! The manager resolves the package's dependencies and runs its scripts, which extracting the
//! files can't do. It needs root, so the command goes through `sudo` unless vendor already runs as
//! root, and `sudo` may ask for a password on the terminal.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Installed, InstallerKind, Outcome};
use crate::error::{Result, VendorError};

/// A package format and the managers that install it, in the order they are tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Deb,
    Rpm,
}

/// A package manager vendor knows how to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    Apt,
    Dnf,
    Zypper,
}

impl Manager {
    /// The name the lockfile records.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Apt => "apt",
            Self::Dnf => "dnf",
            Self::Zypper => "zypper",
        }
    }

    /// The manager the lockfile names `name`.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        [Self::Apt, Self::Dnf, Self::Zypper]
            .into_iter()
            .find(|manager| manager.name() == name)
    }

    /// The program this manager runs as.
    const fn program(self) -> &'static str {
        match self {
            Self::Apt => "apt-get",
            Self::Dnf => "dnf",
            Self::Zypper => "zypper",
        }
    }

    /// The arguments that install the package file at `path`.
    ///
    /// apt needs a path with a `/` to read a file rather than look a name up. zypper refuses an
    /// unsigned local package without its flag, as dnf already allows one.
    fn install_args(self, path: &Path) -> Vec<String> {
        let file = path.display().to_string();
        match self {
            Self::Apt | Self::Dnf => vec!["install".into(), "-y".into(), file],
            Self::Zypper => vec![
                "--non-interactive".into(),
                "install".into(),
                "--allow-unsigned-rpm".into(),
                file,
            ],
        }
    }

    /// The arguments that remove the package named `package`.
    fn remove_args(self, package: &str) -> Vec<String> {
        match self {
            Self::Apt | Self::Dnf => {
                vec!["remove".into(), "-y".into(), "--".into(), package.into()]
            }
            Self::Zypper => vec![
                "--non-interactive".into(),
                "remove".into(),
                "--".into(),
                package.into(),
            ],
        }
    }
}

/// The command that runs `program` with `args` as root: directly when vendor is root, else
/// through `sudo`.
fn as_root(root: bool, program: &str, args: &[String]) -> (String, Vec<String>) {
    if root {
        return (program.to_owned(), args.to_vec());
    }
    let mut full = vec!["--".to_owned(), program.to_owned()];
    full.extend_from_slice(args);
    ("sudo".to_owned(), full)
}

/// Whether vendor runs as root.
fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "0")
}

/// Whether `program` can be run, found on `PATH` as an executable file.
fn on_path(program: &str) -> bool {
    let runnable = |path: std::path::PathBuf| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&path)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        path.is_file()
    };
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|folder| runnable(folder.join(program)))
    })
}

/// Whether `name` is a package name a manager can take as a plain argument: no leading `-`,
/// which would read as an option, and nothing but letters, digits and `+ . - _ ~`.
fn is_package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-' | '_' | '~'))
}

/// The manager that installs `format` on this system.
fn manager_for(format: Format) -> Result<Manager> {
    let candidates: &[Manager] = match format {
        Format::Deb => &[Manager::Apt],
        Format::Rpm => &[Manager::Dnf, Manager::Zypper],
    };
    candidates
        .iter()
        .copied()
        .find(|manager| on_path(manager.program()))
        .ok_or(VendorError::NoPackageManager {
            format: match format {
                Format::Deb => "deb",
                Format::Rpm => "rpm",
            },
        })
}

/// The format of the package at `path`, from its first bytes.
fn format_of(path: &Path) -> Result<Format> {
    let mut head = vec![0u8; 512];
    let read = std::io::Read::read(&mut std::fs::File::open(path)?, &mut head)?;
    match crate::archive::sniff(&head[..read]) {
        Some(crate::archive::ArchiveKind::Deb) => Ok(Format::Deb),
        Some(crate::archive::ArchiveKind::Rpm) => Ok(Format::Rpm),
        _ => Err(VendorError::NotAPackage {
            file: super::file_name(path),
        }),
    }
}

/// Runs `program` with `args` as root, with the terminal attached so `sudo` can ask.
fn run_as_root(program: &str, args: &[String]) -> Result<()> {
    let (program, args) = as_root(is_root(), program, args);
    let status = Command::new(&program)
        .args(&args)
        .status()
        .map_err(|error| VendorError::PackageManagerFailed {
            command: format!("{program} {}", args.join(" ")),
            reason: error.to_string(),
        })?;
    if status.success() {
        return Ok(());
    }
    Err(VendorError::PackageManagerFailed {
        command: format!("{program} {}", args.join(" ")),
        reason: status.to_string(),
    })
}

/// The installed versions and architectures. RPM can keep several instances of one package.
fn installed_versions(manager: Manager, package: &str) -> Vec<String> {
    let output = match manager {
        Manager::Apt => Command::new("dpkg-query")
            .args([
                "-W",
                "-f=${Status}|${Version}|${Architecture}\n",
                "--",
                package,
            ])
            .output(),
        Manager::Dnf | Manager::Zypper => Command::new("rpm")
            .args([
                "-q",
                "--qf",
                "install ok installed|%{EPOCHNUM}:%{VERSION}-%{RELEASE}|%{ARCH}\n",
                "--",
                package,
            ])
            .output(),
    };
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(parse_installed)
        .map(str::to_owned)
        .collect()
}

/// The installed version in a `status|version` line, as the queries above print it.
///
/// dpkg's status is three words, and only `installed` as the last means installed: a purged
/// package reads `not-installed`, and a broken one `half-installed`.
fn parse_installed(line: &str) -> Option<&str> {
    let (status, version) = line.split_once('|')?;
    if status.split_whitespace().nth(2) != Some("installed") {
        return None;
    }
    let version = version.trim();
    (!version.is_empty()).then_some(version)
}

/// The staged file's full package version and architecture, in the installed query's format.
fn staged_version(manager: Manager, path: &Path) -> Result<String> {
    let mut command = match manager {
        Manager::Apt => {
            let mut command = Command::new("dpkg-deb");
            command.args(["--show", "--showformat=${Version}|${Architecture}\n"]);
            command
        }
        Manager::Dnf | Manager::Zypper => {
            let mut command = Command::new("rpm");
            command.args([
                "-qp",
                "--qf",
                "%{EPOCHNUM}:%{VERSION}-%{RELEASE}|%{ARCH}\n",
                "--",
            ]);
            command
        }
    };
    command.arg(path);
    let description = format!("{command:?}");
    let failed = |reason| VendorError::PackageManagerFailed {
        command: description.clone(),
        reason,
    };
    let output = command
        .output()
        .map_err(|error| failed(error.to_string()))?;
    if !output.status.success() {
        return Err(failed(output.status.to_string()));
    }
    let version = String::from_utf8_lossy(&output.stdout);
    let version = version.trim();
    if version
        .split_once('|')
        .is_none_or(|(version, arch)| version.is_empty() || arch.is_empty())
        || version.contains('\n')
    {
        return Err(failed(
            "the package did not report its version and architecture".to_owned(),
        ));
    }
    Ok(version.to_owned())
}

/// Installs the package at `path` through the system's manager, unless that build is already
/// installed and `reinstall` is unset.
///
/// # Errors
///
/// [`VendorError::NotAPackage`] for a file that is neither, [`VendorError::NoPackageManager`]
/// when no manager for its format is on `PATH`, and [`VendorError::PackageManagerFailed`] when
/// the manager fails.
pub fn install(path: &Path, reinstall: bool) -> Result<Outcome> {
    let format = format_of(path)?;
    let package = match format {
        Format::Deb => crate::archive::deb_package_name(path)?,
        Format::Rpm => crate::archive::rpm_package_name(path)?,
    };
    if !is_package_name(&package) {
        return Err(VendorError::NotAPackage {
            file: super::file_name(path),
        });
    }
    let manager = manager_for(format)?;
    let installed = Installed {
        kind: InstallerKind::Package,
        uninstall_key: None,
        display_name: Some(manager.name().to_owned()),
        package: Some(package.clone()),
    };
    let path = std::path::absolute(path)?;
    if !reinstall
        && installed_versions(manager, &package).contains(&staged_version(manager, &path)?)
    {
        return Ok(Outcome {
            installed,
            reboot: false,
            ran: false,
        });
    }
    // An absolute path holds a `/`, which apt needs to read a file.
    run_as_root(manager.program(), &manager.install_args(&path))?;
    Ok(Outcome {
        installed,
        reboot: false,
        ran: true,
    })
}

/// Whether the package an install recorded is still installed.
#[must_use]
pub fn is_present(installed: &Installed) -> bool {
    let (Some(manager), Some(package)) = (
        installed.display_name.as_deref().and_then(Manager::named),
        installed.package.as_deref(),
    ) else {
        return true;
    };
    !installed_versions(manager, package).is_empty()
}

fn remove(installed: &Installed) -> Result<()> {
    let (Some(manager), Some(package)) = (
        installed.display_name.as_deref().and_then(Manager::named),
        installed.package.as_deref(),
    ) else {
        return Ok(());
    };
    if !is_package_name(package) || installed_versions(manager, package).is_empty() {
        return Ok(());
    }
    run_as_root(manager.program(), &manager.remove_args(package))
}

/// The local record for a workspace dependency. Project lockfiles can travel between machines
/// and do not authorize removing a system package.
fn ownership_path(config: &Path, name: &str) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};

    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from(crate::fsx::expand_home("~/.local/state")));
    if !state.is_absolute() {
        return Err(
            std::io::Error::other("could not locate the user's package ownership state").into(),
        );
    }
    let config = std::fs::canonicalize(config)?;
    let mut digest = Sha256::new();
    digest.update(config.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(name);
    Ok(state
        .join("vendorfiles")
        .join("packages")
        .join(format!("{:x}.json", digest.finalize())))
}

/// Records a package installed by this workspace. An already present build grants no ownership.
pub async fn record(config: &Path, name: &str, installed: &Installed) -> Result<()> {
    let path = ownership_path(config, name)?;
    let data = serde_json::to_string(installed).map_err(|error| VendorError::SerializeConfig {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    crate::lockfile::write_string(&path, &data).await
}

/// Removes a package only when the local installation record matches. Returns whether that
/// record existed. With `keep`, forgets ownership and leaves the package installed.
pub async fn uninstall_owned(
    config: &Path,
    name: &str,
    installed: Installed,
    keep: bool,
) -> Result<bool> {
    let path = ownership_path(config, name)?;
    uninstall_recorded(path, installed, keep).await
}

/// Whether this workspace's ownership record matches `installed`, so uninstalling removes the
/// package.
pub async fn owns(config: &Path, name: &str, installed: &Installed) -> bool {
    let Ok(path) = ownership_path(config, name) else {
        return false;
    };
    tokio::fs::read_to_string(&path)
        .await
        .ok()
        .and_then(|data| serde_json::from_str::<Installed>(&data).ok())
        .is_some_and(|recorded| &recorded == installed)
}

async fn uninstall_recorded(path: PathBuf, installed: Installed, keep: bool) -> Result<bool> {
    let data = match tokio::fs::read_to_string(&path).await {
        Ok(data) => data,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(VendorError::ReadFile { path, source }),
    };
    if serde_json::from_str::<Installed>(&data).ok().as_ref() != Some(&installed) {
        return Ok(false);
    }
    if !keep {
        tokio::task::spawn_blocking(move || remove(&installed))
            .await
            .map_err(|error| VendorError::Http(error.to_string()))??;
    }
    match tokio::fs::remove_file(&path).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
        Err(source) => Err(VendorError::WriteFile { path, source }),
    }
}

#[cfg(test)]
mod tests {
    use super::{Manager, as_root};
    use std::path::Path;

    #[test]
    fn each_manager_installs_a_local_file_without_asking() {
        let path = Path::new("/tmp/x/gh_2.0_amd64.deb");
        assert_eq!(
            Manager::Apt.install_args(path),
            ["install", "-y", "/tmp/x/gh_2.0_amd64.deb"]
        );
        assert_eq!(
            Manager::Zypper.install_args(Path::new("/t/a.rpm")),
            [
                "--non-interactive",
                "install",
                "--allow-unsigned-rpm",
                "/t/a.rpm"
            ]
        );
        assert_eq!(Manager::Dnf.remove_args("gh"), ["remove", "-y", "--", "gh"]);
    }

    #[test]
    fn root_runs_the_manager_itself_and_anyone_else_goes_through_sudo() {
        let args = vec!["install".to_owned()];
        assert_eq!(
            as_root(true, "dnf", &args),
            ("dnf".to_owned(), args.clone())
        );
        assert_eq!(
            as_root(false, "dnf", &args),
            (
                "sudo".to_owned(),
                vec!["--".to_owned(), "dnf".to_owned(), "install".to_owned()]
            )
        );
    }

    #[test]
    fn only_an_installed_package_has_a_version() {
        use super::parse_installed;
        assert_eq!(
            parse_installed("install ok installed|2:1.5.0-1|amd64"),
            Some("2:1.5.0-1|amd64")
        );
        assert_eq!(parse_installed("unknown ok not-installed|\n"), None);
        assert_eq!(parse_installed("install ok half-installed|1.0\n"), None);
        assert_eq!(parse_installed("deinstall ok config-files|1.0\n"), None);
        let versions = "install ok installed|0:1.0-1|x86_64\ninstall ok installed|0:1.0-2|x86_64\n";
        let builds: Vec<_> = versions.lines().filter_map(parse_installed).collect();
        assert_eq!(builds, ["0:1.0-1|x86_64", "0:1.0-2|x86_64"]);
        assert!(!builds.contains(&"0:1.0-3|x86_64"));
    }

    #[tokio::test]
    async fn removal_requires_a_matching_local_record() {
        use super::{Installed, InstallerKind, uninstall_recorded};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("package.json");
        let installed = Installed {
            kind: InstallerKind::Package,
            uninstall_key: None,
            display_name: Some("apt".to_owned()),
            package: Some("example".to_owned()),
        };
        assert!(
            !uninstall_recorded(path.clone(), installed.clone(), false)
                .await
                .unwrap()
        );
        let other = Installed {
            package: Some("other".to_owned()),
            ..installed.clone()
        };
        std::fs::write(&path, serde_json::to_string(&other).unwrap()).unwrap();
        assert!(
            !uninstall_recorded(path.clone(), installed.clone(), false)
                .await
                .unwrap()
        );
        assert!(path.exists());
        std::fs::write(&path, serde_json::to_string(&installed).unwrap()).unwrap();
        assert!(
            uninstall_recorded(path.clone(), installed, true)
                .await
                .unwrap()
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_name_that_reads_as_an_option_is_not_a_package() {
        use super::is_package_name;
        assert!(is_package_name("gh"));
        assert!(is_package_name("libstdc++6"));
        assert!(!is_package_name("--eval=%(sh)"));
        assert!(!is_package_name("-oDPkg::Pre-Invoke::=x"));
        assert!(!is_package_name("foo bar"));
        assert!(!is_package_name(""));
    }

    #[test]
    fn the_lockfile_names_its_manager() {
        for manager in [Manager::Apt, Manager::Dnf, Manager::Zypper] {
            assert_eq!(Manager::named(manager.name()), Some(manager));
        }
        assert_eq!(Manager::named("pacman"), None);
    }
}
