//! Installing and removing MSIX packages.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::relaunch::{Running, reopen, running_from};
use super::shell;
use crate::error::{Result, VendorError};
use crate::installer::{Installed, InstallerKind, InstallerOptions, Outcome, msix_family};

/// Where Windows registers the MSIX packages installed for the current user.
const MSIX_PACKAGES: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";

/// Adds an MSIX package. Like the other types, it refuses while the app runs unless relaunch is
/// on, and then has Windows close the app and starts it again afterwards.
pub(super) fn install_msix(name: &str, path: &Path, options: &InstallerOptions) -> Result<Outcome> {
    let family = msix_family(path).ok_or_else(|| VendorError::InstallerError {
        name: name.to_owned(),
        message: "the package has no identity in its manifest".to_owned(),
    })?;
    let program = family.split('_').next().unwrap_or(&family).to_owned();
    let blocked = || VendorError::InstallerBlocked {
        name: name.to_owned(),
        program: program.clone(),
    };
    let folders = msix_folders(&family);
    let running: Vec<Running> = folders.iter().flat_map(|f| running_from(f)).collect();
    let relaunch = options.relaunch == Some(true);
    if !running.is_empty() && !relaunch {
        return Err(blocked());
    }
    let added = powershell(
        name,
        &format!(
            "Add-AppxPackage -Path {}{}",
            ps_quote(&path.to_string_lossy()),
            if relaunch {
                " -ForceApplicationShutdown"
            } else {
                ""
            }
        ),
    );
    reopen(&running);
    // ERROR_PACKAGES_IN_USE: the app was running after all.
    added.map_err(|error| {
        if error.to_string().contains("80073D02") {
            blocked()
        } else {
            error
        }
    })?;
    Ok(Outcome {
        preexisting: !folders.is_empty(),
        installed: Installed {
            kind: InstallerKind::Msix,
            uninstall_key: None,
            display_name: None,
            package: Some(family),
        },
        reboot: false,
        ran: true,
    })
}

pub(super) fn uninstall_msix(name: &str, package: &str) -> Result<()> {
    if !msix_present(package) {
        return Ok(());
    }
    // By family, so a package that only shares the name, from another publisher, stays.
    let select = if package.contains('_') {
        format!(
            "Get-AppxPackage | Where-Object {{ $_.PackageFamilyName -eq {} }}",
            ps_quote(package)
        )
    } else {
        format!("Get-AppxPackage -Name {}", ps_quote(package))
    };
    powershell(name, &format!("{select} | Remove-AppxPackage")).map_err(|error| {
        VendorError::UninstallFailed {
            name: name.to_owned(),
            message: error.to_string(),
        }
    })
}

pub(super) fn msix_present(package: &str) -> bool {
    !msix_folders(package).is_empty()
}

/// The folders the current user's installs of `package` live in, one per installed version.
fn msix_folders(package: &str) -> Vec<PathBuf> {
    let Ok(root) = windows_registry::CURRENT_USER.open(MSIX_PACKAGES) else {
        return Vec::new();
    };
    let Ok(names) = root.keys() else {
        return Vec::new();
    };
    let apps = std::env::var_os("ProgramFiles")
        .map_or_else(|| PathBuf::from(r"C:\Program Files"), PathBuf::from)
        .join("WindowsApps");
    names
        .filter(|full| is_package_of(full, package))
        .map(|full| {
            root.open(&full)
                .and_then(|key| key.get_string("PackageRootFolder"))
                .map_or_else(|_| apps.join(&full), PathBuf::from)
        })
        .collect()
}

/// Whether the full name `full`, like `Name_1.0.0.0_x64__publisherid`, is an install of
/// `package`: a family name, or an identity name alone as earlier builds recorded it.
pub(super) fn is_package_of(full: &str, package: &str) -> bool {
    match package.split_once('_') {
        Some((name, publisher)) => {
            full.starts_with(&format!("{name}_")) && full.ends_with(&format!("_{publisher}"))
        }
        None => full.starts_with(&format!("{package}_")),
    }
}

/// Runs one Windows PowerShell command, where the Appx cmdlets live.
fn powershell(name: &str, command: &str) -> Result<()> {
    let program = shell::system_file(r"WindowsPowerShell\v1.0\powershell.exe");
    let output = Command::new(program)
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(OsStr::new(&format!(
            "$ErrorActionPreference = 'Stop'; {command}"
        )))
        .output()
        .map_err(|error| VendorError::InstallerError {
            name: name.to_owned(),
            message: format!("could not start PowerShell: {error}"),
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("PowerShell reported a failure")
        .to_owned();
    Err(VendorError::InstallerError {
        name: name.to_owned(),
        message,
    })
}

/// A PowerShell single-quoted string, in which only `'` needs escaping.
fn ps_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}
