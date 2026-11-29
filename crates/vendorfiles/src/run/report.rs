//! How `--dry-run` shows an install plan: a labelled block per dependency, under one heading.

use std::fmt::Write;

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

/// Says an offline `update` dry run kept the configured versions, when it was one.
pub(super) fn print_offline_update_note(offline: bool) {
    if offline {
        print_out(&ui::dim(
            "newer versions were not looked up, since --offline asks the network nothing",
        ));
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
    if let Some(program) = &plan.program {
        line(
            &mut out,
            "program",
            &format!("{program}, removed by its uninstaller"),
        );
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
    for (index, path) in plan.deletes.iter().enumerate() {
        let shown = path.strip_prefix(&plan.folder).unwrap_or(path);
        line(
            &mut out,
            if index == 0 { "deletes" } else { "" },
            &shown.display().to_string(),
        );
    }
    if !plan.shortcuts.is_empty() {
        line(&mut out, "shortcuts", &plan.shortcuts.join(", "));
    }
    if plan.fonts {
        line(&mut out, "fonts", "unregistered");
    }
    line(
        &mut out,
        "config",
        if plan.keep {
            "drops the entry and its lock, and keeps every file and program"
        } else {
            "drops the entry and its lock"
        },
    );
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

    if plan.installer_refused {
        line(
            &mut out,
            "installer",
            "would not run, since this config is not your own. --allow-installers runs it",
        );
    } else if plan.installer {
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
    if !plan.shortcuts.is_empty() {
        line(&mut out, "shortcuts", &plan.shortcuts.join(", "));
    }
    for (index, path) in plan.removed.iter().enumerate() {
        let shown = path.strip_prefix(&plan.folder).unwrap_or(path);
        line(
            &mut out,
            if index == 0 { "deletes" } else { "" },
            &shown.display().to_string(),
        );
    }
    out.trim_end().to_owned()
}

/// One labelled line. An empty label continues the line above.
fn line(out: &mut String, label: &str, text: &str) {
    let _ = writeln!(out, "  {}{text}", ui::dim(&format!("{label:<LABEL$}")));
}
