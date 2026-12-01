//! Running an installer dependency's download.

use std::path::Path;

use crate::error::{Result, VendorError};
use crate::fsx::anchor;
use crate::installer::InstallerOptions;
use crate::installer::{self, Installed};
use crate::lockfile::{VendorLock, config_files_to_lock_files, flat_files};
use crate::model::Dependency;
use crate::progress;
use crate::ui;

/// Runs a dependency's downloaded installer from `staging` and reports what it installed.
///
/// `reinstall` runs the installer even when the release is already installed. `relaunch` is
/// `vendorConfig.relaunchPrograms`, which the entry's own `installer.relaunch` overrides.
#[expect(
    clippy::too_many_arguments,
    reason = "the installer's options travel apart from the dependency they belong to"
)]
pub(super) async fn run_installer(
    dependency: &Dependency,
    mut options: InstallerOptions,
    version: &str,
    reinstall: bool,
    workspace: &crate::config::Workspace,
    staging: &Path,
    previous: Option<&VendorLock>,
    progress: &progress::Dependency,
) -> Result<Installed> {
    options.relaunch = Some(
        options
            .relaunch
            .unwrap_or(workspace.config.relaunch_programs),
    );
    // Validation guarantees exactly one file.
    let file = flat_files(&config_files_to_lock_files(&dependency.files, version))
        .into_iter()
        .next()
        .ok_or_else(|| VendorError::InstallerNeedsOneFile {
            name: dependency.name.clone(),
            count: 0,
        })?;
    let path = anchor(staging, file.as_str());
    let name = dependency.name.clone();
    let release = version.to_owned();
    let previous = previous.and_then(|lock| lock.installed.clone());
    let outcome = crate::blocking(move || {
        installer::install(
            &name,
            &path,
            &release,
            reinstall,
            &options,
            previous.as_ref(),
        )
    })
    .await??;
    let config = workspace.file.settings.path.clone();
    let (dependency_name, recorded) = (dependency.name.clone(), outcome.clone());
    let owned =
        crate::blocking(move || installer::record(&config, &dependency_name, &recorded)).await??;
    let installed = &outcome.installed;
    let shown = installed.shown().unwrap_or(&dependency.name);
    let stays = if owned || !installed.is_tracked() {
        ""
    } else {
        ", and vendor did not install it, so `vendor uninstall` leaves it installed"
    };
    if !outcome.ran {
        progress.note(format!(
            "{shown} is already installed at this version, so its installer did not run{stays}"
        ));
        return Ok(outcome.installed);
    }
    let ran = match (&installed.display_name, &installed.package) {
        // A package names the manager that installed it.
        (Some(manager), Some(package)) if installed.kind == installer::InstallerKind::Package => {
            format!("Installed the {package} package with {manager}")
        }
        (Some(display), _) => format!("Ran the {} installer for {display}", installed.kind),
        (None, Some(package)) => format!("Installed the {package} package"),
        (None, None) => format!("Ran the {} installer", installed.kind),
    };
    progress.note(format!("{ran}{stays}"));
    if outcome.reboot {
        ui::warning(format!(
            "Restart Windows to finish installing {}",
            dependency.name
        ));
    }
    if outcome.installed.uninstall_key.is_none() && outcome.installed.package.is_none() {
        ui::warning(format!(
            "{} installed, but vendor could not find it in Apps & Features, so `vendor uninstall` \
             cannot remove it",
            dependency.name
        ));
    }
    Ok(outcome.installed)
}
