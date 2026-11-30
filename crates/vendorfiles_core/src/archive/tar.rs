//! Tar archives, compressed or not.

use std::io::Read;
use std::path::Path;

use super::{Selection, member_out, names_in, package_path, write_member};
use crate::error::Result;

/// Writes out a tar's members: all of them, or only the regular files `selection` still wants.
///
/// A full pass writes regular files, folders and hard links. A symlink comes out only when its
/// target stays inside `dest`, and never on Windows, which refuses one without privileges.
///
/// A selective pass stops at the last wanted member, which is what makes it worth doing for a
/// `.tar.gz`. The entries after the last wanted one are never pulled through the decompressor.
///
/// It does mean the stream's own trailer - a gzip CRC, an xz check - goes unverified, which is
/// the opposite of the choice [`members`] makes a few functions down. Deliberate, and the
/// difference is what each one is for: a listing exists to say what an archive holds, so a
/// stream that does not decode cleanly should say so there rather than at install time, and it
/// pays nothing to read on. Here the bytes wanted are already out and checked - tar carries a
/// checksum in every header - and reading to the end would give up the entire saving to
/// validate blocks nothing is taken from.
pub(super) fn untar(
    reader: impl Read,
    dest: &Path,
    mut selection: Option<&mut Selection>,
) -> Result<()> {
    // A full pass writes under the canonical folder, as tar's own `unpack` does. On Windows its
    // `\\?\` prefix lifts the 260-character path limit.
    let canonical;
    let dest = if selection.is_none() {
        canonical = dest.canonicalize().unwrap_or_else(|_| dest.to_path_buf());
        canonical.as_path()
    } else {
        dest
    };
    let mut tarball = tar::Archive::new(reader);
    let mut written = 0;
    for entry in tarball.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let name = entry.path()?.to_string_lossy().into_owned();
        let Some(out) = member_out(selection.as_deref_mut(), dest, package_path(&name)) else {
            continue;
        };
        if kind.is_file() {
            let mode = entry.header().mode().ok();
            write_member(dest, &out, &mut entry, mode, &mut written)?;
            if let Some(wanted) = selection.as_deref_mut() {
                wanted.claim(&out);
                if wanted.satisfied() {
                    break;
                }
            }
        } else if selection.is_some() {
            // Only regular files come out selectively.
        } else if kind.is_dir() {
            std::fs::create_dir_all(out)?;
        } else if kind.is_hard_link()
            || (kind.is_symlink() && link_stays_inside(&name, entry.link_name()?.as_deref()))
        {
            // `unpack_in` checks that a hard link's source lies inside `dest`.
            entry.unpack_in(dest)?;
        }
    }
    Ok(())
}

/// Whether a symlink named `name` that points at `target` resolves inside the folder it is
/// extracted to. Always false on Windows, which refuses a symlink without privileges.
///
/// Lexical, so a chain of links can still lead out. Installation resolves every member before
/// moving it and refuses one that does.
pub(super) fn link_stays_inside(name: &str, target: Option<&Path>) -> bool {
    if cfg!(windows) {
        return false;
    }
    let Some(target) = target.and_then(Path::to_str) else {
        return false;
    };
    if target.starts_with('/') {
        return false;
    }
    let folder = name.rsplit_once('/').map_or("", |(folder, _)| folder);
    let mut depth = 0usize;
    for part in folder.split('/').chain(target.split('/')) {
        match part {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return false,
            },
            _ => depth += 1,
        }
    }
    true
}

pub(super) fn tar_names(reader: impl Read) -> Result<Vec<String>> {
    names_in(&mut tar::Archive::new(reader))
}
