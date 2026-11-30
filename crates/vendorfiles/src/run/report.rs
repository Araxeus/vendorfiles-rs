//! How `--dry-run` shows an install plan, a labelled block per dependency under one heading,
//! and how `--pr` summarises the changes a run made.

use std::fmt::Write;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use vendorfiles_core::ops::{Change, PlannedInstaller};
use vendorfiles_core::progress::print_out;
use vendorfiles_core::progress::view::human;
use vendorfiles_core::ui;
use vendorfiles_core::{InstallPlan, UninstallPlan};

/// Width of the label column, `shortcuts` plus a gap.
const LABEL: usize = 11;

/// Prints what `plan` would do, as an indented block of labelled lines.
pub(super) fn print_details(plan: &InstallPlan) {
    print_out(&details(plan));
}

/// Prints the plans of a whole `sync` or `update`: a block for each dependency that would
/// change, then one line for the rest.
pub(super) fn print_all(plans: &[InstallPlan]) {
    let (current, changing): (Vec<_>, Vec<_>) = plans.iter().partition(|plan| plan.up_to_date);
    for plan in &changing {
        print_out(&heading(plan));
        print_details(plan);
    }
    if changing.is_empty() {
        print_out("everything is up to date");
    } else if !current.is_empty() {
        let names: Vec<&str> = current.iter().map(|plan| plan.name.as_str()).collect();
        print_out(&ui::dim(&format!("up to date: {}", names.join(", "))));
    }
}

/// Prints only the version each entry would move to, for `update --no-install --dry-run`.
pub(super) fn print_versions(plans: &[InstallPlan]) {
    let moving: Vec<&InstallPlan> = plans.iter().filter(|plan| plan.config_change).collect();
    if moving.is_empty() {
        print_out("everything is up to date");
    }
    for plan in moving {
        print_out(&heading(plan));
    }
}

/// Says an offline `update` dry run kept the configured versions, when it was one.
pub(super) fn print_offline_update_note(offline: bool) {
    if offline {
        print_out(&ui::dim(
            "newer versions were not looked up, since --offline asks the network nothing",
        ));
    }
}

/// Names the config file when a plan would change an entry in it.
pub(super) fn print_config_note(plans: &[InstallPlan], config: &str) {
    if plans.iter().any(|plan| plan.config_change) {
        print_out(&ui::dim(&format!(
            "the changed entries would be saved in {config}"
        )));
    }
}

/// Ends every dry run.
pub(super) fn print_nothing_written() {
    print_out(&ui::dim("nothing was downloaded or written"));
}

/// Ends an `uninstall` dry run.
pub(super) fn print_nothing_changed() {
    print_out(&ui::dim("nothing was deleted or written"));
}

/// What `uninstall` would take out for a whole entry.
pub(super) fn print_uninstall(plan: &UninstallPlan) {
    let mut out = String::new();
    match &plan.version {
        Some(version) => print_out(&format!("{} {version}", plan.name)),
        None => print_out(&plan.name),
    }
    if plan.keep {
        line(&mut out, "keeps", "its files, and any program it installed");
    }
    if !plan.deletes.is_empty() {
        line(&mut out, "folder", &plan.folder.display().to_string());
        paths(&mut out, "deletes", &plan.deletes, &plan.folder);
    }
    paths(&mut out, "shortcuts", &plan.shortcuts, &plan.folder);
    if let Some(program) = &plan.program {
        line(
            &mut out,
            "program",
            &format!("{program}, removed by its uninstaller"),
        );
        if let Some(registered) = &plan.registered {
            line(&mut out, "", registered);
        }
    }
    if let Some(package) = &plan.unowned_package {
        line(
            &mut out,
            "program",
            &format!(
                "{package} stays installed, since this workspace has no record of installing it"
            ),
        );
    }
    if plan.fonts {
        line(&mut out, "fonts", "unregistered");
    }
    let from = |path: &Path| format!("drops the entry from {}", path.display());
    line(&mut out, "config", &from(&plan.config));
    if let Some(lockfile) = &plan.lockfile {
        line(&mut out, "lockfile", &from(lockfile));
    }
    print_out(out.trim_end());
}

/// What `uninstall name:variant` would do: reinstall the entry without that variant's files.
pub(super) fn print_variant_removal(plan: &InstallPlan) {
    print_out(&heading(plan));
    print_details(plan);
}

/// `name old -> new`, or `name version` when the version stays.
fn heading(plan: &InstallPlan) -> String {
    let name = ui::link(&plan.name, &plan.link);
    match plan.previous_version.as_deref() {
        Some(old) if old != plan.version && !plan.version.is_empty() => {
            format!("{name} {} -> {}", ui::red(old), ui::green(&plan.version))
        }
        _ if plan.version.is_empty() => name,
        _ => format!("{name} {}", plan.version),
    }
}

fn details(plan: &InstallPlan) -> String {
    let mut out = String::new();
    if plan.up_to_date {
        line(
            &mut out,
            "status",
            "already installed at this version, nothing would change",
        );
        return out.trim_end().to_owned();
    }

    for (index, download) in plan.downloads.iter().enumerate() {
        let mut text = download.source.clone();
        if let Some(size) = download.size {
            let _ = write!(text, "  {}", human(size));
        }
        let named = !download.outputs.is_empty();
        if named && !download.outputs.iter().eq([&download.source]) {
            let _ = write!(text, "  → {}", download.outputs.join(", "));
        }
        if download.selection {
            text.push_str(if named {
                "  (plus matches found when it installs)"
            } else {
                "  (matched when it installs)"
            });
        }
        line(&mut out, if index == 0 { "download" } else { "" }, &text);
    }
    if plan.downloads.len() > 1 {
        let (bytes, unknown) = plan.total_size();
        let mut total = format!("{} files", plan.downloads.len());
        if bytes > 0 {
            let _ = write!(total, ", {}", human(bytes));
            if unknown {
                total.push_str(" plus files of unknown size");
            }
        }
        line(&mut out, "total", &total);
    }

    if plan.installer == PlannedInstaller::Refused {
        line(
            &mut out,
            "installer",
            "would not run until you trust this config. --trust runs it",
        );
    } else if plan.installer == PlannedInstaller::Runs {
        line(
            &mut out,
            "installer",
            "runs silently, and nothing is kept on disk",
        );
    } else {
        line(&mut out, "folder", &plan.folder.display().to_string());
    }
    if !plan.links.is_empty() {
        line(&mut out, "commands", &plan.links.join(", "));
    }
    paths(&mut out, "shortcuts", &plan.shortcuts, &plan.folder);
    paths(&mut out, "deletes", &plan.removed, &plan.folder);
    paths(&mut out, "outside", &plan.untrusted, &plan.folder);
    if !plan.untrusted.is_empty() {
        line(
            &mut out,
            "",
            "would not be written until you trust this config. --trust writes them",
        );
    }
    out.trim_end().to_owned()
}

/// One path a line under `label`, relative to `folder` when inside it.
fn paths(out: &mut String, label: &str, paths: &[PathBuf], folder: &Path) {
    for (index, path) in paths.iter().enumerate() {
        let shown = path.strip_prefix(folder).unwrap_or(path);
        line(
            out,
            if index == 0 { label } else { "" },
            &shown.display().to_string(),
        );
    }
}

/// One labelled line. An empty label continues the line above.
fn line(out: &mut String, label: &str, text: &str) {
    let _ = writeln!(out, "  {}{text}", ui::dim(&format!("{label:<LABEL$}")));
}

/// Writes the `--pr` summary of `changes` to stdout, without a trailing newline.
///
/// A new dependency has no version to bump from, so it is left out.
pub(super) fn print_pull_request_body(changes: &[Change]) {
    let body = changes
        .iter()
        .filter_map(|change| {
            let from = change.from.as_deref()?;
            Some(format!(
                "* Bump [{}]({}) from ❌ {from} to ✅ {}",
                change.name, change.link, change.to
            ))
        })
        .collect::<Vec<_>>()
        .join(
            "
",
        );
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(body.as_bytes());
    let _ = stdout.flush();
}
