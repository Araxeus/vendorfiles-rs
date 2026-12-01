//! The line `vendor outdated` prints for a stale dependency.

use crate::model::Dependency;
use crate::ui;

/// One line of `vendor outdated` output.
pub(super) fn outdated_line(
    dependency: &Dependency,
    new_version: &str,
    release: Option<&ReleaseLink>,
) -> String {
    let name = ui::link(&dependency.name, &dependency.link());
    let linked = |text: &str| {
        release.map_or_else(|| text.to_owned(), |release| ui::link(text, &release.url))
    };
    let age = release
        .and_then(|release| release.published)
        .map(|published| format!(" {}", ui::dim(&format!("({})", ui::ago(published)))))
        .unwrap_or_default();
    match dependency.version.as_deref() {
        Some(old) if old != new_version => format!(
            "{name} {} -> {}{age}",
            ui::red(old),
            linked(&ui::green(new_version))
        ),
        _ => format!("{name} {}{age}", linked(new_version)),
    }
}

/// Where `outdated` points for a newer GitHub release, and when it was published.
pub(super) struct ReleaseLink {
    pub(super) url: String,
    /// Unix seconds.
    pub(super) published: Option<i64>,
    /// RFC 3339.
    pub(super) date: Option<String>,
}
