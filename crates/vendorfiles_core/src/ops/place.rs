//! Placing extracted archive members at their outputs.

use std::path::{Path, PathBuf};

use crate::error::{Result, VendorError};
use crate::fsx::{self, anchor, join_normalized};
use crate::template::replace_version;

/// Moves extracted archive members into the dependency folder, in declaration order.
pub(super) async fn place_members(
    extracted: &Path,
    pairs: &[(String, String)],
    version: &str,
    folder: &Path,
) -> Result<Vec<PathBuf>> {
    let placed: std::collections::HashMap<String, String> = pairs
        .iter()
        .map(|(from, to)| {
            (
                relative(&replace_version(from, version)),
                relative(&replace_version(to, version)),
            )
        })
        .collect();
    // Every member must resolve inside the extraction, checked before anything moves. A link,
    // or a folder on the way that is one, could otherwise copy a host file into the vendor folder.
    let root = tokio::fs::canonicalize(extracted).await.ok();
    let mut moves = Vec::with_capacity(pairs.len());
    for (from, to) in pairs {
        let source = join_normalized(extracted, &[replace_version(from, version).as_str()]);
        let destination = anchor(folder, replace_version(to, version).as_str());
        if let (Some(root), Ok(real)) = (&root, tokio::fs::canonicalize(&source).await)
            && !real.starts_with(root)
        {
            return Err(VendorError::MoveFailed {
                from: source.display().to_string(),
                to: destination.display().to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "it resolves outside the extracted archive",
                ),
            });
        }
        let is_link = tokio::fs::symlink_metadata(&source)
            .await
            .is_ok_and(|meta| meta.file_type().is_symlink());
        let keep_link = is_link && keeps_its_target(&source, &placed, from, to, version).await;
        moves.push((source, destination, is_link && !keep_link, keep_link));
    }
    // A link that cannot keep its target is copied as that file, while the file is still here.
    moves.sort_by_key(|(_, _, copied, _)| !copied);
    let mut saved = Vec::with_capacity(moves.len());
    for (source, destination, _, keep_link) in moves {
        move_extracted(&source, &destination, keep_link).await?;
        saved.push(destination);
    }
    Ok(saved)
}

/// A relative path with `/` separators and no `.` or empty segments.
pub(super) fn relative(path: &str) -> String {
    path.split(['/', '\\'])
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether the symlink at `source` still points at its own target once moved from `from` to
/// `to`: true when its relative target is placed where the link expects it, as a folder keeps it.
async fn keeps_its_target(
    source: &Path,
    placed: &std::collections::HashMap<String, String>,
    from: &str,
    to: &str,
    version: &str,
) -> bool {
    let Ok(target) = tokio::fs::read_link(source).await else {
        return false;
    };
    let Some(target) = target
        .to_str()
        .filter(|target| !Path::new(target).is_absolute())
    else {
        return false;
    };
    let beside = |path: &str| {
        let path = relative(&replace_version(path, version));
        let parent = path
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent)
            .to_owned();
        resolve(&parent, target)
    };
    match (beside(from), beside(to)) {
        (Some(from), Some(to)) => placed.get(&from) == Some(&to),
        _ => false,
    }
}

/// `target` read from inside `folder`, or `None` when it climbs out of the root.
pub(super) fn resolve(folder: &str, target: &str) -> Option<String> {
    let mut segments: Vec<&str> = folder.split('/').filter(|s| !s.is_empty()).collect();
    for segment in target.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            _ => segments.push(segment),
        }
    }
    Some(segments.join("/"))
}

/// Moves an extracted member into the dependency folder.
///
/// Falls back to copy-then-delete when the temp directory is on another filesystem, which
/// `rename` cannot cross - the reference fails outright in that case.
async fn move_extracted(source: &Path, destination: &Path, keep_link: bool) -> Result<()> {
    let fail = |source_error: std::io::Error| VendorError::MoveFailed {
        from: source.display().to_string(),
        to: destination.display().to_string(),
        source: source_error,
    };

    // `symlink_metadata`: a link's target may already have moved into place before it.
    let kind = tokio::fs::symlink_metadata(source)
        .await
        .map_err(fail)?
        .file_type();
    if fsx::is_running_executable(destination) {
        // The archive member is a new copy of this very binary: hand the swap to `self-replace`
        // rather than trying to move onto an image the operating system has open.
        return fsx::replace_running_executable(source).await;
    }
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(fail)?;
    }
    // A link whose target does not move with it would dangle, so it is copied as its target.
    if kind.is_symlink() && !keep_link {
        fsx::replace_symlink(destination).await.map_err(fail)?;
        tokio::fs::copy(source, destination).await.map_err(fail)?;
        let _ = tokio::fs::remove_file(source).await;
        return Ok(());
    }
    if tokio::fs::rename(source, destination).await.is_ok() {
        return Ok(());
    }
    // A copy would follow a link and duplicate its target, so the link is made again instead.
    if kind.is_symlink() {
        relink(source, destination).await.map_err(fail)?;
    } else {
        fsx::replace_symlink(destination).await.map_err(fail)?;
        tokio::fs::copy(source, destination).await.map_err(fail)?;
    }
    let _ = tokio::fs::remove_file(source).await;
    Ok(())
}

/// Recreates the symlink at `source` as `destination`, pointing where it points.
#[cfg(unix)]
async fn relink(source: &Path, destination: &Path) -> std::io::Result<()> {
    let target = tokio::fs::read_link(source).await?;
    match tokio::fs::remove_file(destination).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    tokio::fs::symlink(target, destination).await
}

/// Windows only makes symlinks in Developer Mode, so a link is copied there.
#[cfg(not(unix))]
async fn relink(source: &Path, destination: &Path) -> std::io::Result<()> {
    tokio::fs::copy(source, destination).await.map(|_| ())
}
